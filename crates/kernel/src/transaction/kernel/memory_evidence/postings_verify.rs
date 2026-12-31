use super::activation::{
    effective_owner_watermark, encode_cleanup_pending_key, read_activation_binding,
    read_verified_capacity,
};
use super::identity::{encode_identity_key, PersistedOwnerScope};
use super::identity_ops::{decode_forward_value, identity_prefix_for};
use super::postings::{posting_scope_prefix, POSTING_PREFIXES};
use super::postings_ops::stage_posting_put;
use super::shadow::{read_shadow_meta, scope_prefix};
use super::*;

const VERIFY_PAGE: usize = 256;

impl Kernel {
    /// Verify the exact temporal posting rows for a verified owner identity generation.
    /// This read-only maintenance check certifies parity at the checked revision.
    pub fn verify_temporal_posting_generation(
        &self,
        subject: &Subject,
        expected_generation: u64,
        expected_revision: u64,
    ) -> KResult<()> {
        if self.standby_catch_up.is_some() || self.field_crypto.is_some() {
            return Err(KError::UnsupportedOperation(
                "temporal posting verification requires a primary with clear posting inputs".into(),
            ));
        }
        let cfg = self
            .memory_scope_key
            .as_ref()
            .ok_or_else(|| invalid("memory scope key is not configured"))?;
        let scope =
            OwnerScope::from_subject(subject).derive_persisted(cfg.key_version(), cfg.key());
        let engine = self.repo.engine();
        let checkpoint = || {
            let auth_generation = {
                let auth = self.auth.read().unwrap();
                auth.require_available()?;
                auth.authorize_parts(
                    subject,
                    &subject.tenant,
                    KOID::ZERO,
                    &SecurityDescriptor {
                        owner: subject.name.clone(),
                        acl: vec![],
                        classification: None,
                    },
                    MEMORY_EVIDENCE_TYPE,
                    Action::Read,
                )?;
                let mask =
                    auth.property_mask(subject, subject.tenant.as_deref(), MEMORY_EVIDENCE_TYPE);
                if ["source_id", "content", "observed_at_ms", "entities"]
                    .iter()
                    .any(|property| mask.hides(property))
                {
                    return Err(KError::UnsupportedOperation(
                        "temporal posting verification requires readable posting inputs".into(),
                    ));
                }
                self.memory_auth_generation.load(Ordering::Acquire)
            };
            let _pipe = self.pipe.lock().unwrap();
            if self.memory_auth_generation.load(Ordering::Acquire) != auth_generation {
                return Err(KError::Retryable(
                    "temporal posting authorization changed".into(),
                ));
            }
            if !read_activation_binding(engine)?
                .is_some_and(|binding| binding.matches_key(cfg.key_version(), cfg.key()))
            {
                return Err(invalid(
                    "temporal posting scope key does not match the store binding",
                ));
            }
            if engine.get(&encode_cleanup_pending_key(&scope))?.is_some() {
                return Err(KError::Retryable("memory posting cleanup pending".into()));
            }
            let meta = read_shadow_meta(engine, &scope)?;
            if meta.generation == 0
                || meta.generation != expected_generation
                || meta.revision != expected_revision
                || meta.key_version != cfg.key_version()
                || !matches!(
                    meta.phase,
                    IndexPhase::Shadow | IndexPhase::Canary | IndexPhase::Active
                )
                || meta.verified_at_head == 0
                || meta.verified_at_head != effective_owner_watermark(engine, &scope)?
            {
                return Err(KError::Retryable(
                    "temporal posting verification requires current identity parity".into(),
                ));
            }
            let capacity = read_verified_capacity(
                engine,
                meta.generation,
                &scope,
                MemoryRecordClass::Evidence,
            )?;
            Ok((meta, capacity, auth_generation))
        };
        let before = checkpoint()?;
        let result =
            self.check_temporal_postings(subject, &scope, expected_generation, before.1, cfg);
        if checkpoint()? != before {
            return Err(KError::Retryable(
                "temporal posting verification snapshot changed".into(),
            ));
        }
        result
    }

    fn check_temporal_postings(
        &self,
        subject: &Subject,
        scope: &PersistedOwnerScope,
        generation: u64,
        capacity: OwnerCapacity,
        cfg: &MemoryScopeKeyConfig,
    ) -> KResult<()> {
        if capacity.count > MAX_RECORDS as u64 || capacity.encoded_bytes > MAX_SCAN_BYTES as u64 {
            return Err(invalid(
                "temporal posting inventory exceeds verification capacity",
            ));
        }
        let engine = self.repo.engine();
        let family = identity_prefix_for(MemoryRecordClass::Evidence);
        let prefix = scope_prefix(family, generation, scope);
        let mut after = None;
        let mut remaining = capacity.count;
        let mut remaining_bytes = capacity.encoded_bytes;
        let mut expected = [0u64; 3];
        loop {
            let limit = (remaining + 1).min(VERIFY_PAGE as u64) as usize;
            let page = engine.scan_page(&prefix, after.as_deref(), limit)?;
            if page.is_empty() {
                break;
            }
            remaining = remaining.checked_sub(page.len() as u64).ok_or_else(|| {
                invalid("temporal posting identity inventory exceeds verified count")
            })?;
            after = page.last().map(|(key, _)| key.clone());
            for (key, value) in page {
                let identity = decode_forward_value(&value)?;
                let ko = self
                    .head_object(&identity.koid)?
                    .ok_or_else(|| invalid("temporal posting identity has no canonical head"))?;
                if ko.koid != identity.koid
                    || ko.version != identity.version
                    || ko.metadata.type_name != MEMORY_EVIDENCE_TYPE
                    || ko.metadata.tenant != subject.tenant
                    || ko.security.owner != subject.name
                    || !self.memory_writer_recorded(&ko.koid)?
                {
                    return Err(invalid(
                        "temporal posting identity differs from canonical head",
                    ));
                }
                self.auth
                    .read()
                    .unwrap()
                    .authorize(subject, &ko, Action::Read)?;
                let canonical = canonical_contribution_for_ko(&ko, scope.key_version, cfg.key())?;
                if key != encode_identity_key(family, generation, scope, &canonical.identity)
                    || identity.digest != canonical.digest
                {
                    return Err(invalid(
                        "temporal posting identity differs from canonical head",
                    ));
                }
                remaining_bytes = remaining_bytes
                    .checked_sub(canonical.charged_bytes)
                    .ok_or_else(|| {
                        invalid("temporal posting identity inventory exceeds verified bytes")
                    })?;

                let mut batch = WriteBatch::new();
                stage_canonical_temporal_postings(&mut batch, generation, scope, &ko)?;
                if batch.puts.is_empty() {
                    continue;
                }
                let keys: Vec<_> = batch.puts.iter().map(|(key, _)| key.as_slice()).collect();
                let stored = engine.get_many(&keys)?;
                if stored.len() != batch.puts.len()
                    || stored
                        .iter()
                        .zip(&batch.puts)
                        .any(|(stored, (_, value))| stored.as_ref() != Some(value))
                {
                    return Err(invalid(
                        "temporal posting rows differ from canonical evidence",
                    ));
                }
                expected[0] += 1;
                expected[1] += batch.puts.len() as u64 - 2;
                expected[2] += 1;
            }
        }
        if remaining != 0 || remaining_bytes != 0 {
            return Err(invalid("temporal posting identity inventory is incomplete"));
        }

        // Every expected key was read above; exact cardinality excludes extra keys.
        for (family, mut remaining) in POSTING_PREFIXES.into_iter().zip(expected) {
            let prefix = posting_scope_prefix(family, generation, scope);
            let mut after = None;
            loop {
                let limit = (remaining + 1).min(VERIFY_PAGE as u64) as usize;
                let page = engine.scan_page(&prefix, after.as_deref(), limit)?;
                if page.is_empty() {
                    break;
                }
                remaining = remaining
                    .checked_sub(page.len() as u64)
                    .ok_or_else(|| invalid("temporal posting generation has extra rows"))?;
                after = page.last().map(|(key, _)| key.clone());
            }
            if remaining != 0 {
                return Err(invalid("temporal posting generation is incomplete"));
            }
        }
        Ok(())
    }
}

fn stage_canonical_temporal_postings(
    batch: &mut WriteBatch,
    generation: u64,
    scope: &PersistedOwnerScope,
    ko: &KnowledgeObject,
) -> KResult<()> {
    if ko.lifecycle.state == LifecycleState::Deleted {
        return Ok(());
    }
    let properties = &ko.properties;
    if !properties.contains_key("observed_at_ms") {
        return Ok(());
    }
    let observed = int_value(properties, "observed_at_ms")
        .ok_or_else(|| invalid("canonical observation has invalid posting time"))?;
    let source = text_value(properties, "source_id")
        .ok_or_else(|| invalid("canonical observation has invalid posting source"))?;
    text_value(properties, "content")
        .ok_or_else(|| invalid("canonical observation has invalid content"))?;
    let entities: Vec<_> = match properties.get("entities") {
        None => Vec::new(),
        Some(Value::List(values)) if values.len() <= MAX_ENTITIES_PER_RECORD => values
            .iter()
            .map(|value| match value {
                Value::Text(label) if bounded(label, 1024) => Ok(label.as_str()),
                _ => Err(invalid("canonical observation has invalid posting entity")),
            })
            .collect::<KResult<_>>()?,
        _ => {
            return Err(invalid(
                "canonical observation has invalid posting entities",
            ))
        }
    };
    stage_posting_put(
        batch, generation, scope, source, observed, &ko.koid, &entities,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvidenceMethod, ForgetMode, ManualClock, MemoryEngine};
    use std::sync::Mutex;

    type ScanAction = Box<dyn FnOnce() + Send>;

    #[derive(Default)]
    struct ObservedStore {
        inner: MemoryEngine,
        during_posting_scan: Mutex<Option<ScanAction>>,
    }

    impl StorageEngine for ObservedStore {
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
            if POSTING_PREFIXES
                .iter()
                .any(|family| prefix.starts_with(family))
            {
                let action = self.during_posting_scan.lock().unwrap().take();
                if let Some(action) = action {
                    action();
                }
            }
            // Exercise the storage contract for short, nonterminal pages.
            self.inner.scan_page(prefix, after, limit.min(1))
        }
        fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
            self.inner.write_batch(batch)
        }
    }

    const KEY_V1: [u8; 32] = [42; 32];

    struct Fixture {
        store: Arc<ObservedStore>,
        kernel: Kernel,
        owner: Subject,
        index: ShadowParityOutcome,
        postings: WriteBatch,
    }

    fn fixture() -> Fixture {
        let store = Arc::new(ObservedStore::default());
        let kernel = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 11)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let mut owner = Subject::new("alice");
        owner.tenant = Some("tenant".into());
        let mut observations = Vec::new();
        for (event, observed_at_ms) in [("dated", Some(29)), ("undated", None)] {
            observations.push(MemoryEvidenceRecord {
                source_id: "source".into(),
                event_id: Some(event.into()),
                observed_at_ms,
                content: event.into(),
                modality: "text".into(),
                entities: vec!["  Cedar  ".into(), "CEDAR".into(), "oak".into()],
                evidence: vec![Evidence {
                    source_artifact: "artifact".into(),
                    location: None,
                    method: EvidenceMethod::HumanProvided,
                    confidence: 1.0,
                    revision: None,
                }],
                ..Default::default()
            });
        }
        kernel
            .append_memory_evidence(owner.clone(), "fixture", observations)
            .unwrap();
        kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        let index = kernel
            .verify_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        let observation = kernel
            .owned_memory(&owner, MEMORY_EVIDENCE_TYPE)
            .unwrap()
            .into_iter()
            .find(|ko| int_value(&ko.properties, "observed_at_ms") == Some(29))
            .unwrap();
        let scope = OwnerScope::from_subject(&owner).derive_persisted(1, &KEY_V1);
        let mut postings = WriteBatch::new();
        super::super::postings_ops::stage_posting_put(
            &mut postings,
            index.generation,
            &scope,
            "source",
            29,
            &observation.koid,
            &["cedar", "oak"],
        );
        assert_eq!(postings.puts.len(), 4);
        Fixture {
            store,
            kernel,
            owner,
            index,
            postings,
        }
    }

    impl Fixture {
        fn verify(&self) -> KResult<()> {
            self.kernel.verify_temporal_posting_generation(
                &self.owner,
                self.index.generation,
                self.index.revision,
            )
        }
    }

    #[test]
    fn posting_generation_requires_exact_rows_and_values() {
        let f = fixture();
        assert!(f.verify().is_err(), "empty posting generation passed");
        f.store.write_batch(&f.postings).unwrap();
        f.verify().unwrap();
        for (key, value) in &f.postings.puts {
            let mut change = WriteBatch::new();
            change.del(key.clone());
            f.store.write_batch(&change).unwrap();
            assert!(f.verify().is_err(), "missing row passed");
            let mut change = WriteBatch::new();
            change.put(key.clone(), b"incorrect".to_vec());
            f.store.write_batch(&change).unwrap();
            assert!(f.verify().is_err(), "bad value passed");
            change.puts.clear();
            change.put(key.clone(), value.clone());
            f.store.write_batch(&change).unwrap();
        }
        f.verify().unwrap();
    }

    #[test]
    fn posting_generation_rejects_coordinated_inventory_and_capacity_loss() {
        use super::super::identity::{encode_capacity_key, encode_capacity_value};

        let f = fixture();
        let scope = OwnerScope::from_subject(&f.owner).derive_persisted(1, &KEY_V1);
        let class = MemoryRecordClass::Evidence;
        let prefix = scope_prefix(identity_prefix_for(class), f.index.generation, &scope);
        let mut batch = WriteBatch::new();
        for (key, _) in f.store.scan(&prefix).unwrap() {
            batch.del(key);
        }
        assert_eq!(batch.dels.len(), 2);
        let capacity =
            read_verified_capacity(f.store.as_ref(), f.index.generation, &scope, class).unwrap();
        batch.put(
            encode_capacity_key(f.index.generation, &scope, class),
            encode_capacity_value(&OwnerCapacity {
                count: 0,
                encoded_bytes: 0,
                ..capacity
            }),
        );
        f.store.write_batch(&batch).unwrap();
        assert_eq!(
            f.kernel
                .owned_memory(&f.owner, MEMORY_EVIDENCE_TYPE)
                .unwrap()
                .len(),
            2
        );
        assert!(
            f.verify().is_err(),
            "empty derived state hid canonical evidence"
        );
    }

    #[test]
    fn posting_generation_rejects_extras_and_incomplete_identity_inventory() {
        let f = fixture();
        f.store.write_batch(&f.postings).unwrap();
        let other_scope =
            OwnerScope::from_subject(&Subject::new("other")).derive_persisted(1, &KEY_V1);
        let mut unrelated = WriteBatch::new();
        stage_posting_put(
            &mut unrelated,
            f.index.generation,
            &other_scope,
            "source",
            29,
            &KOID::ZERO,
            &["cedar"],
        );
        f.store.write_batch(&unrelated).unwrap();
        f.verify().unwrap();

        for prefix in POSTING_PREFIXES {
            let (key, value) = f
                .postings
                .puts
                .iter()
                .find(|(key, _)| key.starts_with(prefix))
                .unwrap();
            let extra = [key.as_slice(), &[0]].concat();
            let mut change = WriteBatch::new();
            change.put(extra.clone(), value.clone());
            f.store.write_batch(&change).unwrap();
            assert!(
                matches!(f.verify(), Err(KError::InvalidObject(message)) if message.contains("extra rows"))
            );
            change.puts.clear();
            change.del(extra);
            f.store.write_batch(&change).unwrap();
        }
        let scope = OwnerScope::from_subject(&f.owner).derive_persisted(1, &KEY_V1);
        let family = identity_prefix_for(MemoryRecordClass::Evidence);
        let (key, value) = f
            .store
            .scan(&scope_prefix(family, f.index.generation, &scope))
            .unwrap()
            .remove(0);
        let mut change = WriteBatch::new();
        change.del(key);
        f.store.write_batch(&change).unwrap();
        assert!(
            matches!(f.verify(), Err(KError::InvalidObject(message)) if message.contains("identity inventory is incomplete"))
        );

        let fake = encode_identity_key(family, f.index.generation, &scope, "forged");
        change.dels.clear();
        change.put(fake, value);
        f.store.write_batch(&change).unwrap();
        assert!(
            matches!(f.verify(), Err(KError::InvalidObject(message)) if message.contains("differs from canonical head"))
        );
    }

    #[test]
    fn posting_generation_ignores_another_owners_pending_erase() {
        let f = fixture();
        f.store.write_batch(&f.postings).unwrap();
        let other = Subject::new("other");
        f.kernel
            .append_memory_evidence(
                other.clone(),
                "other",
                vec![MemoryEvidenceRecord {
                    source_id: "source".into(),
                    event_id: Some("other-record".into()),
                    content: "other".into(),
                    modality: "text".into(),
                    evidence: vec![Evidence {
                        source_artifact: "artifact".into(),
                        location: None,
                        method: EvidenceMethod::HumanProvided,
                        confidence: 1.0,
                        revision: None,
                    }],
                    ..Default::default()
                }],
            )
            .unwrap();
        let target = f.kernel.owned_memory(&other, MEMORY_EVIDENCE_TYPE).unwrap()[0].koid;
        f.kernel
            .forget(&other, &target, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(f.kernel.has_pending_memory_erases().unwrap());
        f.verify().unwrap();
    }

    #[test]
    fn posting_generation_rejects_a_concurrent_rebuild() {
        let f = fixture();
        f.store.write_batch(&f.postings).unwrap();
        let writer = f.kernel.clone_handle();
        let owner = f.owner.clone();
        *f.store.during_posting_scan.lock().unwrap() = Some(Box::new(move || {
            assert!(
                writer.pipe.try_lock().is_ok(),
                "posting scan holds the writer lock"
            );
            writer
                .build_memory_identity_shadow(&owner, 1, &KEY_V1)
                .unwrap();
        }));
        assert!(matches!(f.verify(), Err(KError::Retryable(_))));
        assert!(f.store.during_posting_scan.lock().unwrap().is_none());
    }

    #[test]
    fn posting_generation_rechecks_authorization_after_the_scan() {
        let f = fixture();
        f.store.write_batch(&f.postings).unwrap();
        let writer = f.kernel.clone_handle();
        let mut admin = Subject::new("operator");
        admin.tenant = f.owner.tenant.clone();
        admin.roles.push("admin".into());
        *f.store.during_posting_scan.lock().unwrap() = Some(Box::new(move || {
            writer
                .deploy_policy(
                    "Deny during verification",
                    "Deny",
                    "alice",
                    "Read",
                    MEMORY_EVIDENCE_TYPE,
                    None,
                    &admin,
                )
                .unwrap();
        }));
        assert!(matches!(f.verify(), Err(KError::AccessDenied { .. })));
    }

    #[test]
    fn posting_generation_respects_read_policy_before_scanning() {
        let f = fixture();
        f.store.write_batch(&f.postings).unwrap();
        let mut admin = Subject::new("operator");
        admin.tenant = f.owner.tenant.clone();
        admin.roles.push("admin".into());
        f.kernel
            .deploy_property_policy(
                "Mask posting source",
                "Deny",
                "alice",
                "Read",
                MEMORY_EVIDENCE_TYPE,
                "properties",
                &Value::List(vec![Value::Text("source_id".into())]),
                &admin,
            )
            .unwrap();
        assert!(
            matches!(f.verify(), Err(KError::UnsupportedOperation(message)) if message.contains("readable posting inputs"))
        );
        f.kernel
            .deploy_policy(
                "Deny posting reads",
                "Deny",
                "alice",
                "Read",
                MEMORY_EVIDENCE_TYPE,
                None,
                &admin,
            )
            .unwrap();
        // Preflight even when the requested revision cannot name any inventory.
        assert!(matches!(
            f.kernel.verify_temporal_posting_generation(&f.owner, 0, 0),
            Err(KError::AccessDenied { .. })
        ));
    }
}
