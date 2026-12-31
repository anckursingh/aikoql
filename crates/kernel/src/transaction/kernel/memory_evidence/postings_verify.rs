use super::*;

impl Kernel {
    pub fn verify_temporal_posting_generation(
        &self,
        _subject: &Subject,
        _expected_generation: u64,
        _expected_revision: u64,
    ) -> KResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvidenceMethod, ManualClock, MemoryEngine};

    const KEY_V1: [u8; 32] = [42; 32];

    struct Fixture {
        store: Arc<MemoryEngine>,
        kernel: Kernel,
        owner: Subject,
        index: ShadowParityOutcome,
        postings: WriteBatch,
    }

    fn fixture() -> Fixture {
        let store = Arc::new(MemoryEngine::new());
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
}
