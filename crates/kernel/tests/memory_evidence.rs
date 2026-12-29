use aikoql_kernel::*;
use std::sync::Arc;

#[test]
fn native_memory_replay_search_and_owner_scope() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        9,
    )
    .unwrap();
    let alice = Subject::new("alice");
    let record = MemoryEvidenceRecord {
        source_id: "session-1".into(),
        event_id: Some("turn-1".into()),
        content: "The blue bicycle arrived on Monday".into(),
        modality: "text".into(),
        observed_at_ms: Some(1000),
        evidence: vec![Evidence::new("session-1", EvidenceMethod::HumanProvided)],
        ..Default::default()
    };
    assert_eq!(
        kernel
            .append_memory_evidence(alice.clone(), "batch-1", vec![record.clone()])
            .unwrap()
            .inserted,
        1
    );
    assert_eq!(
        kernel
            .append_memory_evidence(alice.clone(), "batch-1", vec![record.clone()])
            .unwrap()
            .inserted,
        1
    );
    assert_eq!(
        kernel
            .append_memory_evidence(alice.clone(), "batch-2", vec![record])
            .unwrap()
            .inserted,
        0
    );
    let query = MemoryEvidenceQuery {
        text: "blue bicycle".into(),
        limit: 10,
        ..Default::default()
    };
    let hits = kernel.search_memory_evidence(alice, &query).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].passages.len(), 1);
    assert!(kernel
        .search_memory_evidence(Subject::new("bob"), &query)
        .unwrap()
        .is_empty());
}

fn evidence_record(
    source: &str,
    content: &str,
    event: Option<&str>,
    time: u64,
) -> MemoryEvidenceRecord {
    MemoryEvidenceRecord {
        source_id: source.into(),
        event_id: event.map(str::to_owned),
        content: content.into(),
        modality: "text".into(),
        observed_at_ms: Some(time),
        evidence: vec![Evidence::new(source, EvidenceMethod::HumanProvided)],
        ..Default::default()
    }
}

#[test]
fn native_memory_temporal_and_model_scope_survive_restart() {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10000));
    let k = Kernel::open(store.clone(), clock.clone(), 10).unwrap();
    let caller = Subject::new("alice");
    let mut first = evidence_record("source", "blue bicycle", Some("one"), 100);
    first.vector = Some(MemoryVector {
        model: "bge@revision".into(),
        values: vec![1., 0.],
    });
    let mut second = evidence_record("source", "red bicycle", Some("two"), 200);
    second.vector = Some(MemoryVector {
        model: "bge@revision".into(),
        values: vec![0., 1.],
    });
    let mut clip = evidence_record("visual", "screenshot", Some("one"), 100);
    clip.modality = "image".into();
    clip.vector = Some(MemoryVector {
        model: "clip@revision".into(),
        values: vec![1., 0.],
    });
    k.append_memory_evidence(caller.clone(), "batch", vec![first, second, clip])
        .unwrap();
    drop(k);
    let k = Kernel::open(store, clock, 10).unwrap();
    let q = MemoryEvidenceQuery {
        vectors: vec![MemoryVector {
            model: "bge@revision".into(),
            values: vec![1., 0.],
        }],
        limit: 10,
        ..Default::default()
    };
    let result = k
        .search_memory_evidence_with_diagnostics(caller.clone(), &q)
        .unwrap();
    assert!(!result.diagnostics.cache_hit);
    assert_eq!(result.diagnostics.persisted_lexical_rows, 3);
    let hits = result.sources;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].source_id, "source");
    assert_eq!(
        hits[0].passages[0].properties.get("content"),
        Some(&Value::Text("blue bicycle".into()))
    );
    assert_eq!(hits[0].passages[0].evidence().len(), 1);
    assert_eq!(hits[0].passages[0].content_trust(), ContentTrust::Untrusted);
    let q = MemoryEvidenceQuery {
        text: "bicycle".into(),
        observed_from_ms: Some(200),
        observed_before_ms: Some(201),
        limit: 10,
        ..Default::default()
    };
    let hits = k.search_memory_evidence(caller, &q).unwrap();
    assert_eq!(hits[0].passages.len(), 1);
    assert_eq!(
        hits[0].passages[0].properties.get("content"),
        Some(&Value::Text("red bicycle".into()))
    );
}

#[test]
fn native_memory_invalid_batch_rolls_back_and_generic_writes_fail() {
    let k = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        11,
    )
    .unwrap();
    let caller = Subject::new("alice");
    let valid = evidence_record("s", "unique observation", Some("episode"), 100);
    let mut malformed = valid.clone();
    malformed.evidence.clear();
    assert!(k
        .append_memory_evidence(caller.clone(), "one", vec![valid.clone(), malformed])
        .is_err());
    let q = MemoryEvidenceQuery {
        text: "unique".into(),
        limit: 10,
        ..Default::default()
    };
    assert!(k
        .search_memory_evidence(caller.clone(), &q)
        .unwrap()
        .is_empty());
    assert_eq!(
        k.append_memory_evidence(caller.clone(), "one", vec![valid.clone()])
            .unwrap()
            .inserted,
        1
    );
    let mut changed = valid.clone();
    changed.content = "changed".into();
    assert!(k
        .append_memory_evidence(caller.clone(), "one", vec![changed.clone()])
        .is_err());
    assert!(k
        .append_memory_evidence(caller.clone(), "two", vec![changed])
        .is_err());
    let metadata = Metadata {
        type_name: MEMORY_EVIDENCE_TYPE.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    };
    assert!(k
        .remember(RememberRequest::create(caller.clone(), metadata.clone()))
        .is_err());
    let hits = k.search_memory_evidence(caller.clone(), &q).unwrap();
    let koid = hits[0].passages[0].koid;
    assert!(k
        .remember(RememberRequest::update(caller.clone(), koid, metadata))
        .is_err());
    let anonymous = evidence_record("s", "unique observation", None, 100);
    assert_eq!(
        k.append_memory_evidence(
            caller.clone(),
            "three",
            vec![anonymous.clone(), anonymous.clone()]
        )
        .unwrap()
        .inserted,
        2
    );
    assert_eq!(
        k.append_memory_evidence(caller, "four", vec![anonymous])
            .unwrap()
            .inserted,
        1
    );
}

#[test]
fn native_memory_receipt_and_event_stay_spent_after_tombstone() {
    let store = Arc::new(MemoryEngine::new());
    let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10000)), 17).unwrap();
    let caller = Subject::new("alice");
    let record = evidence_record("s", "blue bicycle", Some("e"), 100);
    let receipt = k
        .append_memory_evidence(caller.clone(), "batch", vec![record.clone()])
        .unwrap();
    let q = MemoryEvidenceQuery {
        text: "bicycle".into(),
        limit: 5,
        ..Default::default()
    };
    let koid = k.search_memory_evidence(caller.clone(), &q).unwrap()[0].passages[0].koid;
    let lexical_key = [b"memory-lexical-v1/".as_slice(), koid.as_bytes()].concat();
    assert!(
        aikoql_kernel::storage::store::StorageEngine::get(&*store, &lexical_key)
            .unwrap()
            .is_some()
    );
    let manifest = k.scan_by_type(&caller, MEMORY_BATCH_TYPE).unwrap()[0].koid;
    let before = k.journal_head().unwrap();
    let mut verify = VerificationRequest::new(caller.clone(), koid);
    verify.evidence = vec![Evidence::new("verifier", EvidenceMethod::TestObservation)];
    assert!(k.verify_knowledge(verify).is_err());
    assert!(k
        .attach_semantic(
            caller.clone(),
            koid,
            SemanticBlock {
                embedding_model: Some("changed".into()),
                embedding: Some(vec![1.]),
                confidence: None,
                source: None,
                summary: None
            },
            None
        )
        .is_err());
    assert!(k
        .forget(caller.clone(), &manifest, ForgetMode::Tombstone, None, None)
        .is_err());
    assert_eq!(k.journal_head().unwrap(), before);
    k.forget(caller.clone(), &koid, ForgetMode::Tombstone, None, None)
        .unwrap();
    assert_eq!(
        k.append_memory_evidence(caller.clone(), "batch", vec![record.clone()])
            .unwrap(),
        receipt
    );
    assert_eq!(
        k.append_memory_evidence(caller.clone(), "another-batch", vec![record])
            .unwrap()
            .deduplicated,
        1
    );
    assert!(k
        .search_memory_evidence(caller.clone(), &q)
        .unwrap()
        .is_empty());
    k.forget(caller, &koid, ForgetMode::Erase, None, None)
        .unwrap();
    assert!(
        aikoql_kernel::storage::store::StorageEngine::get(&*store, &lexical_key)
            .unwrap()
            .is_none()
    );
}

#[test]
fn native_memory_same_id_concurrent_batches_and_tenants() {
    let kernel = Arc::new(
        Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(10000)),
            18,
        )
        .unwrap(),
    );
    let left = Subject::new("alice").in_tenant("left");
    let right = Subject::new("alice").in_tenant("right");
    let record = evidence_record("s", "blue bicycle", Some("event"), 100);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            kernel
                .append_memory_evidence(left.clone(), "same", vec![record.clone()])
                .unwrap()
        });
        let second = scope.spawn(|| {
            kernel
                .append_memory_evidence(left.clone(), "same", vec![record.clone()])
                .unwrap()
        });
        assert_eq!(first.join().unwrap(), second.join().unwrap());
    });
    let mut other = record;
    other.content = "red bicycle".into();
    assert_eq!(
        kernel
            .append_memory_evidence(right.clone(), "same", vec![other])
            .unwrap()
            .inserted,
        1
    );
    let query = MemoryEvidenceQuery {
        text: "blue".into(),
        limit: 5,
        ..Default::default()
    };
    assert_eq!(
        kernel.search_memory_evidence(left, &query).unwrap().len(),
        1
    );
    assert!(kernel
        .search_memory_evidence(right, &query)
        .unwrap()
        .is_empty());
}

#[test]
fn native_memory_writer_and_receipt_survive_real_storage_restart() {
    let path = std::env::temp_dir().join(format!("aikoql-memory-p0-reopen-{}", std::process::id()));
    let caller = Subject::new("alice");
    let record = evidence_record("s", "blue bicycle", Some("e"), 100);
    {
        let store = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&path).unwrap());
        let k = Kernel::open(store, Arc::new(ManualClock::new(10000)), 19).unwrap();
        assert_eq!(
            k.append_memory_evidence(caller.clone(), "batch", vec![record.clone()])
                .unwrap()
                .inserted,
            1
        );
    }
    {
        let store = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&path).unwrap());
        let k = Kernel::open(store, Arc::new(ManualClock::new(10000)), 19).unwrap();
        assert_eq!(
            k.append_memory_evidence(caller.clone(), "batch", vec![record.clone()])
                .unwrap()
                .inserted,
            1
        );
        assert_eq!(
            k.append_memory_evidence(caller.clone(), "overlap", vec![record])
                .unwrap()
                .deduplicated,
            1
        );
        let q = MemoryEvidenceQuery {
            text: "bicycle".into(),
            limit: 5,
            ..Default::default()
        };
        let result = k
            .search_memory_evidence_with_diagnostics(caller, &q)
            .unwrap();
        assert_eq!(result.sources[0].passages.len(), 1);
        assert!(!result.diagnostics.cache_hit);
        assert_eq!(result.diagnostics.persisted_lexical_rows, 1);
    }
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn native_memory_missing_legacy_lexical_row_falls_back_to_canonical_evidence() {
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10000));
    let caller = Subject::new("alice");
    let k = Kernel::open(store.clone(), clock.clone(), 20).unwrap();
    let record = evidence_record("s", "Café bicycles and bike-racks", Some("e"), 100);
    k.append_memory_evidence(caller.clone(), "batch", vec![record])
        .unwrap();
    let query = MemoryEvidenceQuery {
        text: "cafe bicycle bike-rack".into(),
        limit: 5,
        ..Default::default()
    };
    let original = k.search_memory_evidence(caller.clone(), &query).unwrap();
    let koid = original[0].passages[0].koid;
    drop(k);
    let mut batch = WriteBatch::new();
    batch.del([b"memory-lexical-v1/".as_slice(), koid.as_bytes()].concat());
    store.write_batch(&batch).unwrap();
    let k = Kernel::open(store, clock, 20).unwrap();
    let result = k
        .search_memory_evidence_with_diagnostics(caller, &query)
        .unwrap();
    assert_eq!(result.diagnostics.persisted_lexical_rows, 0);
    assert_eq!(result.sources[0].passages[0].koid, koid);
    assert_eq!(result.sources[0].score, original[0].score);
}

#[test]
fn native_memory_lexical_backfill_previews_resumes_and_preserves_rankings() {
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    let path = std::env::temp_dir().join(format!("aikoql-lexical-backfill-{}", std::process::id()));
    let store = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&path).unwrap());
    let clock = Arc::new(ManualClock::new(10000));
    let caller = Subject::new("alice");
    let admin = Subject::with_roles("root", &["admin"]);
    let mut k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
    let records = (0..130)
        .map(|i| {
            evidence_record(
                &format!("source-{i}"),
                &format!("blue bicycle ticket-{i:05}"),
                Some(&format!("event-{i}")),
                100,
            )
        })
        .collect();
    k.append_memory_evidence(caller.clone(), "batch", records)
        .unwrap();
    let mut delete = WriteBatch::new();
    let ids = k.scan_by_type(&caller, MEMORY_EVIDENCE_TYPE).unwrap();
    for row in &ids {
        delete.del([b"memory-lexical-v1/".as_slice(), row.koid.as_bytes()].concat());
    }
    store.write_batch(&delete).unwrap();
    let query = MemoryEvidenceQuery {
        text: "ticket-00042".into(),
        limit: 5,
        ..Default::default()
    };
    let baseline = k.search_memory_evidence(caller.clone(), &query).unwrap();
    let head = k.journal_head().unwrap();
    let before = k
        .backfill_memory_lexical(&admin, &MemoryLexicalBackfillQuery::default())
        .unwrap();
    assert!(before.dry_run && !before.done);
    assert_eq!(before.examined, 128);
    assert_eq!(before.prepared, 128);
    assert_eq!(before.written, 0);
    assert!(store.scan(b"memory-lexical-v1/").unwrap().is_empty());
    assert!(store
        .scan(b"meta/memory-lexical-backfill-v1/")
        .unwrap()
        .is_empty());
    assert!(k
        .backfill_memory_lexical(&caller, &MemoryLexicalBackfillQuery::default())
        .is_err());
    assert!(k
        .backfill_memory_lexical(
            &admin.clone().in_tenant("tenant-a"),
            &MemoryLexicalBackfillQuery::default()
        )
        .is_err());
    let apply = MemoryLexicalBackfillQuery {
        dry_run: false,
        ..Default::default()
    };
    let first = k.backfill_memory_lexical(&admin, &apply).unwrap();
    assert_eq!(first.written, 128);
    assert_eq!(first.next_cursor, before.next_cursor);
    assert_eq!(k.journal_head().unwrap(), head);
    drop(k);
    drop(store);
    let store = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&path).unwrap());
    k = Kernel::open(store.clone(), clock.clone(), 42).unwrap();
    let second = k.backfill_memory_lexical(&admin, &apply).unwrap();
    assert_eq!(second.written, 2);
    assert!(second.done);
    assert_eq!(
        k.backfill_memory_lexical(&admin, &apply).unwrap().written,
        0
    );
    let result = k
        .search_memory_evidence_with_diagnostics(caller, &query)
        .unwrap();
    assert_eq!(result.diagnostics.persisted_lexical_rows, 130);
    assert_eq!(result.sources[0].source_id, baseline[0].source_id);
    assert_eq!(result.sources[0].score, baseline[0].score);
    assert_eq!(k.journal_head().unwrap(), head);
    drop(k);
    let standby = Kernel::open_standby(store, clock, 42).unwrap();
    assert!(standby.backfill_memory_lexical(&admin, &apply).is_err());
    drop(standby);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn native_memory_lexical_backfill_honors_payload_limit() {
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    let store = Arc::new(MemoryEngine::new());
    let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10000)), 43).unwrap();
    let caller = Subject::new("alice");
    let admin = Subject::with_roles("root", &["admin"]);
    let text = "bicycle ".repeat(15000);
    let records = (0..40)
        .map(|i| evidence_record(&format!("s-{i}"), &text, Some(&format!("e-{i}")), 100))
        .collect();
    k.append_memory_evidence(caller.clone(), "batch", records)
        .unwrap();
    let mut batch = WriteBatch::new();
    for row in k.scan_by_type(&caller, MEMORY_EVIDENCE_TYPE).unwrap() {
        batch.del([b"memory-lexical-v1/".as_slice(), row.koid.as_bytes()].concat());
    }
    store.write_batch(&batch).unwrap();
    let first = k
        .backfill_memory_lexical(
            &admin,
            &MemoryLexicalBackfillQuery {
                dry_run: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(first.payload_bytes <= 4 * 1024 * 1024);
    assert!(first.examined < 40 && !first.done && first.written == first.examined);
    let second = k
        .backfill_memory_lexical(
            &admin,
            &MemoryLexicalBackfillQuery {
                dry_run: false,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(second.done);
    assert_eq!(first.written + second.written, 40);
}

fn memory_policy(k: &Kernel, principal: &str, action: &str, hidden: Option<&str>) {
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (name, value) in [
        ("name", "memory-policy"),
        ("effect", "deny"),
        ("principal", principal),
        ("action", action),
        ("resource_type", MEMORY_EVIDENCE_TYPE),
    ] {
        req.properties
            .insert(name.into(), Value::Text(value.into()));
    }
    if let Some(property) = hidden {
        req.properties.insert(
            "properties".into(),
            Value::List(vec![Value::Text(property.into())]),
        );
    }
    k.remember(req).unwrap();
}

#[test]
fn native_memory_respects_type_write_and_property_read_policies() {
    let k = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        21,
    )
    .unwrap();
    let caller = Subject::new("alice");
    let mut record = evidence_record("s", "blue bicycle", Some("first"), 100);
    record.entities = vec!["confidential-entity".into()];
    record.vector = Some(MemoryVector {
        model: "model".into(),
        values: vec![1., 0.],
    });
    k.append_memory_evidence(caller.clone(), "batch", vec![record.clone()])
        .unwrap();
    memory_policy(&k, "alice", "read", Some("entities"));
    let q = MemoryEvidenceQuery {
        text: "blue bicycle".into(),
        limit: 5,
        ..Default::default()
    };
    let hits = k.search_memory_evidence(caller.clone(), &q).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(!hits[0].passages[0].properties.contains_key("entities"));
    assert!(hits[0].passages[0].semantic.is_none());
    let secret = MemoryEvidenceQuery {
        text: "confidential entity".into(),
        limit: 5,
        ..Default::default()
    };
    assert!(k
        .search_memory_evidence(caller.clone(), &secret)
        .unwrap()
        .is_empty());
    record.event_id = Some("second".into());
    let head = k.journal_head().unwrap();
    assert!(k
        .append_memory_evidence(caller, "another", vec![record.clone()])
        .is_err());
    assert_eq!(k.journal_head().unwrap(), head);
    memory_policy(&k, "bob", "write", None);
    let head = k.journal_head().unwrap();
    assert!(k
        .append_memory_evidence(Subject::new("bob"), "batch", vec![record])
        .is_err());
    assert_eq!(k.journal_head().unwrap(), head);
}

#[test]
fn native_memory_rejects_append_that_would_exhaust_scan_capacity() {
    let k = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        22,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let original = evidence_record("s", "blue bicycle", Some("first"), 100);
    let receipt = k
        .append_memory_evidence(owner.clone(), "first", vec![original.clone()])
        .unwrap();
    let before = k.journal_head().unwrap();
    let large = "x".repeat(128 * 1024);
    let records = (0..270)
        .map(|i| evidence_record("large", &large, Some(&format!("event-{i}")), 100))
        .collect();
    assert!(k
        .append_memory_evidence(owner.clone(), "large", records)
        .is_err());
    assert_eq!(k.journal_head().unwrap(), before);
    assert_eq!(
        k.append_memory_evidence(owner.clone(), "first", vec![original])
            .unwrap(),
        receipt
    );
    let q = MemoryEvidenceQuery {
        text: "blue bicycle".into(),
        limit: 5,
        ..Default::default()
    };
    assert_eq!(k.search_memory_evidence(owner, &q).unwrap().len(), 1);
}

#[test]
fn native_memory_lexical_retrieval_handles_inflections_and_preserves_identifiers() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        31,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let record = evidence_record(
        "network",
        "Established connections ref123",
        Some("one"),
        100,
    );
    kernel
        .append_memory_evidence(owner.clone(), "batch", vec![record])
        .unwrap();
    let query = MemoryEvidenceQuery {
        text: "connect".into(),
        limit: 5,
        ..Default::default()
    };
    assert_eq!(
        kernel
            .search_memory_evidence(owner.clone(), &query)
            .unwrap()[0]
            .source_id,
        "network"
    );
    let exact = MemoryEvidenceQuery {
        text: "ref123".into(),
        limit: 5,
        ..Default::default()
    };
    assert_eq!(
        kernel
            .search_memory_evidence(owner.clone(), &exact)
            .unwrap()[0]
            .source_id,
        "network"
    );
    let unrelated = MemoryEvidenceQuery {
        text: "ref124".into(),
        limit: 5,
        ..Default::default()
    };
    assert!(kernel
        .search_memory_evidence(owner, &unrelated)
        .unwrap()
        .is_empty());
}

#[test]
fn native_memory_lexical_compound_identifiers_and_accent_normalization() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        33,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let record = evidence_record("correct", "Café appointment ref-123", Some("one"), 100);
    let other = evidence_record("other", "ref-124 unrelated record", Some("two"), 100);
    kernel
        .append_memory_evidence(owner.clone(), "batch", vec![record, other])
        .unwrap();
    let query = MemoryEvidenceQuery {
        text: "cafe".into(),
        limit: 5,
        ..Default::default()
    };
    assert_eq!(
        kernel
            .search_memory_evidence(owner.clone(), &query)
            .unwrap()
            .iter()
            .map(|hit| hit.source_id.as_str())
            .collect::<Vec<_>>(),
        vec!["correct"]
    );
    let query = MemoryEvidenceQuery {
        text: "ref-124".into(),
        limit: 5,
        ..Default::default()
    };
    assert_eq!(
        kernel
            .search_memory_evidence(owner.clone(), &query)
            .unwrap()
            .iter()
            .map(|hit| hit.source_id.as_str())
            .collect::<Vec<_>>(),
        vec!["other"]
    );
    let missing = MemoryEvidenceQuery {
        text: "ref-125".into(),
        limit: 5,
        ..Default::default()
    };
    assert!(kernel
        .search_memory_evidence(owner, &missing)
        .unwrap()
        .is_empty());
}

#[test]
fn native_memory_index_reuses_postings_and_invalidates_after_write() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        41,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let records = (0..100)
        .map(|i| {
            evidence_record(
                &format!("s{i:03}"),
                &format!("item unique{i:03}"),
                Some("one"),
                100,
            )
        })
        .collect();
    kernel
        .append_memory_evidence(owner.clone(), "batch", records)
        .unwrap();
    let query = MemoryEvidenceQuery {
        text: "unique042".into(),
        limit: 5,
        ..Default::default()
    };
    let first = kernel
        .search_memory_evidence_with_diagnostics(owner.clone(), &query)
        .unwrap();
    assert!(!first.diagnostics.cache_hit);
    assert_eq!(first.sources[0].source_id, "s042");
    let second = kernel
        .search_memory_evidence_with_diagnostics(owner.clone(), &query)
        .unwrap();
    assert!(second.diagnostics.cache_hit);
    assert_eq!(second.diagnostics.records_indexed, 100);
    assert_eq!(second.diagnostics.postings_examined, 1);
    assert_eq!(second.diagnostics.materialized, 1);
    assert_eq!(
        first.sources[0].passages[0].koid,
        second.sources[0].passages[0].koid
    );
    kernel
        .append_memory_evidence(
            owner.clone(),
            "next",
            vec![evidence_record("new", "unique042", Some("one"), 200)],
        )
        .unwrap();
    let third = kernel
        .search_memory_evidence_with_diagnostics(owner.clone(), &query)
        .unwrap();
    assert!(!third.diagnostics.cache_hit);
    assert_eq!(third.diagnostics.records_indexed, 101);
    assert_eq!(third.sources.len(), 2);
    let denied = kernel
        .search_memory_evidence_with_diagnostics(Subject::new("bob"), &query)
        .unwrap();
    assert!(denied.sources.is_empty());
}

#[test]
fn native_memory_context_walks_observed_chronology_and_visible_entity_bridges() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        43,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let mut before = evidence_record("a", "earlier", Some("one"), 100);
    before.entities = vec!["Case Alpha".into()];
    let mut anchor = evidence_record("a", "anchor", Some("two"), 200);
    anchor.entities = vec!["Case Alpha".into()];
    let later = evidence_record("a", "later", Some("three"), 300);
    let mut bridge = evidence_record("b", "related observation", Some("one"), 250);
    bridge.entities = vec!["case alpha".into()];
    let mut undated = evidence_record("b", "unknown time", Some("two"), 150);
    undated.observed_at_ms = None;
    undated.entities = vec!["Case Alpha".into()];
    kernel
        .append_memory_evidence(
            owner.clone(),
            "batch",
            vec![before, anchor, later, bridge, undated],
        )
        .unwrap();
    let query = MemoryEvidenceQuery {
        text: "anchor".into(),
        limit: 1,
        ..Default::default()
    };
    let anchor_id = kernel
        .search_memory_evidence(owner.clone(), &query)
        .unwrap()[0]
        .passages[0]
        .koid;
    let request = MemoryContextQuery {
        anchor_koid: anchor_id.to_hex(),
        max_hops: 2,
        max_nodes: 10,
        entity_branches: 1,
        observed_before_ms: Some(300),
        ..Default::default()
    };
    let context = kernel.walk_memory_context(owner.clone(), &request).unwrap();
    assert_eq!(context.nodes.len(), 3);
    assert_eq!(context.nodes[0].evidence.koid, anchor_id);
    assert!(context
        .nodes
        .iter()
        .any(|node| node.relation == MemoryContextRelation::Previous));
    assert!(context
        .nodes
        .iter()
        .any(|node| node.relation == MemoryContextRelation::SharedEntity));
    assert!(kernel
        .walk_memory_context(Subject::new("bob"), &request)
        .is_err());
}

#[test]
fn native_memory_model_assessment_is_calibrated_abstains_and_keeps_epistemic_state() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        46,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let first = evidence_record("s", "office opens monday", Some("first"), 100);
    let second = evidence_record("s", "office is closed monday", Some("second"), 200);
    let mut thought = evidence_record("s", "speculation about office", Some("third"), 300);
    thought.kind = Some("agent_thought".into());
    kernel
        .append_memory_evidence(owner.clone(), "batch", vec![first, second, thought])
        .unwrap();
    let q = MemoryEvidenceQuery {
        text: "office".into(),
        limit: 5,
        ..Default::default()
    };
    let rows = kernel
        .search_memory_evidence(owner.clone(), &q)
        .unwrap()
        .remove(0)
        .passages;
    let scores = rows
        .iter()
        .map(|ko| {
            let content = match &ko.properties["content"] {
                Value::Text(v) => v,
                _ => unreachable!(),
            };
            MemoryScoredEvidence {
                koid: ko.koid.to_hex(),
                version: ko.version,
                complete: true,
                chunks: vec![if content.contains("opens") {
                    [0.9, 0.05, 0.05]
                } else {
                    [0.05, 0.05, 0.9]
                }],
            }
        })
        .collect();
    let policy = MemoryAssessmentPolicy {
        model_id: format!("fixture@{}", "a".repeat(40)),
        support_threshold: Some(0.8),
        contradiction_threshold: Some(0.8),
        calibration: None,
    };
    let q = MemoryAssessmentQuery {
        claim: "office opens monday".into(),
        policy: policy.clone(),
        scores,
    };
    let before = kernel.journal_head().unwrap();
    let result = kernel.assess_memory_evidence(owner.clone(), &q).unwrap();
    assert_eq!(result.verdict, MemoryVerdict::Conflicted);
    assert_eq!(result.supporting.len(), 1);
    assert_eq!(result.contradicting.len(), 1);
    assert_eq!(result.skipped_passages, 1);
    assert_eq!(kernel.journal_head().unwrap(), before);
    assert_eq!(
        policy.classify(&[[0.3, 0.4, 0.3]]).unwrap(),
        MemoryVerdict::Insufficient
    );
    assert!(policy.classify(&[[0.9, 0.9, 0.9]]).is_err());
    assert!(kernel
        .assess_memory_evidence(Subject::new("bob"), &q)
        .is_err());
}

#[test]
fn native_memory_index_matches_reference_for_filtered_model_and_phrase_queries() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        48,
    )
    .unwrap();
    let owner = Subject::new("alice");
    let mut records = Vec::new();
    for (i, (source, text, time, model, values)) in [
        ("a", "ref-123 incident blue", 100, "model-one", vec![1., 0.]),
        ("a", "ref-123 closed", 200, "model-one", vec![0., 1.]),
        ("b", "ref-124 incident red", 100, "model-one", vec![1., 0.]),
        ("c", "ref-123 incident", 300, "model-two", vec![1., 0.]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut record = evidence_record(source, text, Some(&format!("event-{i}")), time);
        record.vector = Some(MemoryVector {
            model: model.into(),
            values,
        });
        records.push(record);
    }
    kernel
        .append_memory_evidence(owner.clone(), "batch", records)
        .unwrap();
    let compare = |query: &MemoryEvidenceQuery| {
        let indexed = kernel
            .search_memory_evidence_with_diagnostics(owner.clone(), query)
            .unwrap();
        let reference = kernel
            .search_memory_evidence_reference(owner.clone(), query)
            .unwrap();
        let shape = |result: MemorySearchResult| {
            result
                .sources
                .into_iter()
                .map(|hit| {
                    (
                        hit.source_id,
                        hit.score.to_bits(),
                        hit.passages
                            .into_iter()
                            .map(|ko| ko.koid)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(indexed), shape(reference));
    };
    compare(&MemoryEvidenceQuery {
        text: "ref-123".into(),
        limit: 5,
        ..Default::default()
    });
    compare(&MemoryEvidenceQuery {
        text: "incident".into(),
        observed_before_ms: Some(250),
        limit: 5,
        ..Default::default()
    });
    compare(&MemoryEvidenceQuery {
        text: "incident".into(),
        source_id: Some("a".into()),
        limit: 5,
        ..Default::default()
    });
    compare(&MemoryEvidenceQuery {
        text: "incident".into(),
        vectors: vec![
            MemoryVector {
                model: "model-one".into(),
                values: vec![1., 0.],
            },
            MemoryVector {
                model: "model-two".into(),
                values: vec![1., 0.],
            },
        ],
        limit: 5,
        ..Default::default()
    });
    compare(&MemoryEvidenceQuery {
        observed_from_ms: Some(100),
        observed_before_ms: Some(250),
        limit: 5,
        ..Default::default()
    });
    memory_policy(&kernel, "alice", "read", Some("content"));
    let q = MemoryEvidenceQuery {
        text: "incident".into(),
        limit: 5,
        ..Default::default()
    };
    let masked = kernel
        .search_memory_evidence_with_diagnostics(owner, &q)
        .unwrap();
    assert!(!masked.diagnostics.indexed);
    assert!(masked.sources.is_empty());
}

#[test]
fn native_memory_context_does_not_infer_order_between_equal_timestamps() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10000)),
        52,
    )
    .unwrap();
    let owner = Subject::new("alice");
    kernel
        .append_memory_evidence(
            owner.clone(),
            "batch",
            vec![
                evidence_record("s", "anchor", Some("first"), 100),
                evidence_record("s", "other", Some("second"), 100),
            ],
        )
        .unwrap();
    let hits = kernel
        .search_memory_evidence(
            owner.clone(),
            &MemoryEvidenceQuery {
                text: "anchor".into(),
                limit: 1,
                ..Default::default()
            },
        )
        .unwrap();
    let result = kernel
        .walk_memory_context(
            owner,
            &MemoryContextQuery {
                anchor_koid: hits[0].passages[0].koid.to_hex(),
                max_hops: 1,
                entity_branches: 0,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(result.nodes.len(), 2);
    assert_eq!(result.nodes[1].relation, MemoryContextRelation::SameTime);
}

#[test]
fn alternating_subjects_keep_independent_index_cache_hits() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        53,
    )
    .unwrap();
    let alice = Subject::new("alice");
    let bob = Subject::new("bob");
    kernel
        .append_memory_evidence(
            alice.clone(),
            "alice-batch",
            vec![evidence_record(
                "alice-s",
                "quarterly budget forecast for alpha",
                Some("ev-a1"),
                100,
            )],
        )
        .unwrap();
    kernel
        .append_memory_evidence(
            bob.clone(),
            "bob-batch",
            vec![evidence_record(
                "bob-s",
                "quarterly budget forecast for beta",
                Some("ev-b1"),
                101,
            )],
        )
        .unwrap();
    let q = MemoryEvidenceQuery {
        text: "quarterly budget forecast".into(),
        limit: 5,
        ..Default::default()
    };

    // First query for each subject builds its own cache entry (miss, miss).
    let a1 = kernel
        .search_memory_evidence_with_diagnostics(alice.clone(), &q)
        .unwrap();
    let b1 = kernel
        .search_memory_evidence_with_diagnostics(bob.clone(), &q)
        .unwrap();
    assert!(!a1.diagnostics.cache_hit);
    assert!(!b1.diagnostics.cache_hit);
    assert_eq!(a1.sources.len(), 1);
    assert_eq!(a1.sources[0].source_id, "alice-s");
    assert_eq!(b1.sources.len(), 1);
    assert_eq!(b1.sources[0].source_id, "bob-s");

    // Alternating back (A, B, A, B) must HIT the multi-subject LRU cache every time.
    let a2 = kernel
        .search_memory_evidence_with_diagnostics(alice.clone(), &q)
        .unwrap();
    let b2 = kernel
        .search_memory_evidence_with_diagnostics(bob.clone(), &q)
        .unwrap();
    assert!(a2.diagnostics.cache_hit, "alice must not be evicted by bob");
    assert!(b2.diagnostics.cache_hit, "bob must not be evicted by alice");
    assert_eq!(a2.sources[0].source_id, "alice-s");
    assert_eq!(b2.sources[0].source_id, "bob-s");
}

/// R2-03: Exercise concurrent appends, overlapping idempotent replay, conflicting replay,
/// and real hard erasure (`ForgetMode::Erase`) directly through the production `Arc<Kernel>`
/// runtime without any external test-only mutex.
#[test]
fn r2_03_kernel_runtime_concurrent_appends_conflict_and_erasure() {
    let kernel = Arc::new(
        Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(50_000)),
            9,
        )
        .unwrap(),
    );
    let alice = Subject::new("alice");

    // 1. 8 concurrent threads append distinct events + 1 shared overlapping event via real Kernel.
    let shared_ev = evidence_record("src-shared", "shared fact alpha", Some("ev-shared"), 100);
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8u32)
        .map(|t| {
            let k = Arc::clone(&kernel);
            let s = alice.clone();
            let bar = Arc::clone(&barrier);
            let shared = shared_ev.clone();
            std::thread::spawn(move || {
                bar.wait();
                let own = evidence_record(
                    "src-conc",
                    &format!("concurrent fact unique-{t}"),
                    Some(&format!("ev-{t}")),
                    200 + t as u64,
                );
                k.append_memory_evidence(s, &format!("batch-{t}"), vec![shared, own])
            })
        })
        .collect();

    let mut total_inserted = 0usize;
    let mut total_dedup = 0usize;
    for h in handles {
        let res = h.join().unwrap().expect("concurrent append must succeed");
        total_inserted += res.inserted;
        total_dedup += res.deduplicated;
    }
    // Across 8 threads: 8 unique events + exactly 1 copy of shared event = 9 inserted, 7 deduped.
    assert_eq!(total_inserted, 9);
    assert_eq!(total_dedup, 7);

    // 2. Conflicting replay (same event_id, different content) MUST be rejected loudly.
    let conflicting = evidence_record("src-shared", "TAMPERED fact beta", Some("ev-shared"), 100);
    assert!(
        kernel
            .append_memory_evidence(alice.clone(), "batch-conflict", vec![conflicting])
            .is_err(),
        "conflicting replay must fail under kernel transaction serialization"
    );

    // 3. Hard erasure (`ForgetMode::Erase`) removes the target and subsequent search excludes it.
    let hits = kernel
        .search_memory_evidence(
            alice.clone(),
            &MemoryEvidenceQuery {
                text: "unique-3".into(),
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    let victim_koid = hits[0].passages[0].koid;
    kernel
        .forget(alice.clone(), &victim_koid, ForgetMode::Erase, None, None)
        .unwrap();
    let after = kernel
        .search_memory_evidence(
            alice,
            &MemoryEvidenceQuery {
                text: "unique-3".into(),
                limit: 10,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(after.is_empty(), "erased record must not be served");
}
