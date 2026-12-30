//! P0·3G owner-local memory watermarks (`mw/<scope>`, `mwo/`) and two-phase
//! unlocked shadow build (`R8-08`) integration tests.

use aikoql_kernel::knowledge::kom::{Metadata, Value};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::transaction::kernel::{IndexPhase, MemoryScopeKeyConfig};
use aikoql_kernel::{
    Evidence, EvidenceMethod, Kernel, ManualClock, MemoryEvidenceRecord, RememberRequest, Subject,
};
use std::sync::Arc;

const KEY_V1: [u8; 32] = *b"p03g-owner-wm-key-v1-01234567890";

fn owner(name: &str, tenant: &str) -> Subject {
    let mut s = Subject::new(name);
    s.roles = vec!["agent".into()];
    s.tenant = Some(tenant.into());
    s
}

fn ev_record(source: &str, event_id: &str, content: &str, ts_ms: u64) -> MemoryEvidenceRecord {
    MemoryEvidenceRecord {
        source_id: source.into(),
        event_id: Some(event_id.into()),
        content: content.into(),
        modality: "text".into(),
        observed_at_ms: Some(ts_ms),
        evidence: vec![Evidence::new(source, EvidenceMethod::HumanProvided)],
        ..Default::default()
    }
}

fn promote_active(k: &Kernel, s: &Subject) -> u64 {
    k.build_memory_identity_shadow(s, 1, &KEY_V1).unwrap();
    let ver = k.verify_memory_identity_shadow(s, 1, &KEY_V1).unwrap();
    assert!(ver.is_clean(), "expected clean shadow: {ver:?}");
    let active = k
        .promote_memory_identity_index(s, ver.generation, ver.revision, IndexPhase::Active)
        .unwrap();
    assert_eq!(active.phase, IndexPhase::Active);
    active.generation
}

#[test]
fn p0_3g_other_owner_and_unrelated_writes_do_not_invalidate_active_owner() {
    let store = Arc::new(MemoryEngine::new());
    let k = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 7)
        .unwrap()
        .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
    let alice = owner("alice", "tenant-a");
    let bob = owner("bob", "tenant-b");

    // 1. Seed Alice and promote her to Active.
    k.append_memory_evidence(
        alice.clone(),
        "alice-seed",
        vec![ev_record("s1", "a1", "alice initial", 10)],
    )
    .unwrap();
    let alice_gen = promote_active(&k, &alice);
    let head_after_alice = k.journal_head().unwrap().0;

    // 2. Bob (configured) appends 5 memory records -> global journal_head advances!
    let bob_batch: Vec<_> = (0..5)
        .map(|i| ev_record("sb", &format!("b-{i}"), &format!("bob {i}"), 20 + i))
        .collect();
    k.append_memory_evidence(bob, "bob-batch", bob_batch)
        .unwrap();

    // 3. Write an unrelated non-memory object -> global journal_head advances again!
    let mut note = RememberRequest::create(
        alice.clone(),
        Metadata {
            type_name: "aikoql:note".into(),
            tenant: alice.tenant.clone(),
            schema_version: 1,
            tags: vec![],
        },
    );
    note.properties
        .insert("body".into(), Value::Text("unrelated note".into()));
    k.remember(note).unwrap();
    assert!(k.journal_head().unwrap().0 > head_after_alice);

    // 4. Alice appends AND replays on her existing Active projection:
    //    MUST stay Active with ZERO canonical scans and clean parity!
    let before = k.memory_identity_metrics();
    let res = k
        .append_memory_evidence(
            alice.clone(),
            "alice-after-others",
            vec![
                ev_record("s1", "a1", "alice initial", 10),
                ev_record("s1", "a2", "alice second", 30),
            ],
        )
        .unwrap();
    let after = k.memory_identity_metrics();
    assert_eq!(res.inserted, 1);
    assert_eq!(res.deduplicated, 1);
    assert_eq!(
        after.canonical_scans, before.canonical_scans,
        "other owners' and unrelated writes must NOT force Alice to scan canonically"
    );
    assert!(
        after.indexed_probes > before.indexed_probes,
        "Alice must continue probing her Active index"
    );

    let meta = k.memory_identity_shadow_meta(&alice, 1, &KEY_V1).unwrap();
    assert_eq!(meta.generation, alice_gen);
    assert_eq!(meta.phase, IndexPhase::Active);
    let ver = k.verify_memory_identity_shadow(&alice, 1, &KEY_V1).unwrap();
    assert!(ver.is_clean(), "Alice parity must remain clean: {ver:?}");
    assert_eq!(ver.evidence.canonical_count, 2);
}

#[test]
fn p0_3g_opt_out_memory_write_still_invalidates_active_owner() {
    let store = Arc::new(MemoryEngine::new());
    let k_cfg = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 7)
        .unwrap()
        .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
    let alice = owner("alice", "tenant-a");

    k_cfg
        .append_memory_evidence(
            alice.clone(),
            "seed",
            vec![ev_record("s1", "a1", "initial", 10)],
        )
        .unwrap();
    promote_active(&k_cfg, &alice);

    // Unconfigured (opt-out) handle writes a memory record -> bumps mwo/!
    let k_un = Kernel::open(store, Arc::new(ManualClock::new(20_000)), 7).unwrap();
    k_un.append_memory_evidence(
        alice.clone(),
        "opt-out-write",
        vec![ev_record("s1", "a-opt", "opt out payload", 20)],
    )
    .unwrap();

    // Alice's next append MUST fall back canonically and mark the stale projection Dirty (R11-01).
    let before = k_cfg.memory_identity_metrics();
    let replay = k_cfg
        .append_memory_evidence(
            alice.clone(),
            "dup-check",
            vec![ev_record("s1", "a-opt", "opt out payload", 20)],
        )
        .unwrap();
    assert_eq!(replay.inserted, 0);
    assert_eq!(replay.deduplicated, 1);
    assert!(
        k_cfg.memory_identity_metrics().canonical_scans > before.canonical_scans,
        "opt-out memory write must trigger canonical fallback"
    );

    k_cfg
        .append_memory_evidence(
            alice.clone(),
            "after-opt-out",
            vec![ev_record("s1", "a2", "after gap", 30)],
        )
        .unwrap();
    let meta = k_cfg
        .memory_identity_shadow_meta(&alice, 1, &KEY_V1)
        .unwrap();
    assert_eq!(meta.phase, IndexPhase::Dirty);
    assert_eq!(meta.verified_at_head, 0);
}

#[test]
fn p0_3g_unlocked_shadow_build_tolerates_unrelated_writers_and_publishes_cleanly() {
    let store = Arc::new(MemoryEngine::new());
    let k = Kernel::open(store, Arc::new(ManualClock::new(10_000)), 7)
        .unwrap()
        .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
    let alice = owner("alice", "tenant-a");
    let bob = owner("bob", "tenant-b");

    let seed: Vec<_> = (0..100)
        .map(|i| ev_record("s1", &format!("ev-{i}"), &format!("payload {i}"), 10 + i))
        .collect();
    k.append_memory_evidence(alice.clone(), "seed-100", seed)
        .unwrap();

    // Unrelated owner writes concurrently while Alice's two-phase unlocked shadow build runs.
    let k_bob = k.clone_handle();
    let b_handle = std::thread::spawn(move || {
        for i in 0..10u64 {
            k_bob
                .append_memory_evidence(
                    bob.clone(),
                    &format!("bob-c-{i}"),
                    vec![ev_record(
                        "sb",
                        &format!("bc-{i}"),
                        "concurrent bob",
                        500 + i,
                    )],
                )
                .unwrap();
        }
    });

    let (built, lock_us) = k
        .build_memory_identity_shadow_timed(&alice, 1, &KEY_V1)
        .expect("unlocked shadow build must succeed despite unrelated owner writes");
    b_handle.join().unwrap();

    assert_eq!(built.phase, IndexPhase::Shadow);
    assert_eq!(built.verified_at_head, 0);
    eprintln!("p0_3g unlocked shadow build (100 records): pipe_hold_us={lock_us}");

    let ver = k.verify_memory_identity_shadow(&alice, 1, &KEY_V1).unwrap();
    assert!(ver.is_clean(), "shadow parity must be clean: {ver:?}");
    assert_eq!(ver.evidence.canonical_count, 100);
}

#[test]
fn p0_3g_mismatched_key_append_tombstone_erase_invalidate_active_owner() {
    use aikoql_kernel::ForgetMode;

    const KEY_V2: [u8; 32] = *b"p03g-other-wm-key-v2-98765432101";

    // Helper: Alice promotes Active under K1 (establishes store binding mbd/ = K1),
    // then a separate handle opens WITH mismatched key K2 (simulating restart with wrong key).
    let setup = || {
        let store = Arc::new(MemoryEngine::new());
        let k1 = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 7)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        let alice = owner("alice", "tenant-a");
        k1.append_memory_evidence(
            alice.clone(),
            "seed",
            vec![ev_record("s1", "a1", "initial", 10)],
        )
        .unwrap();
        promote_active(&k1, &alice);
        let k2 = Kernel::open(store, Arc::new(ManualClock::new(20_000)), 7)
            .unwrap()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(2, KEY_V2).unwrap());
        (k1, k2, alice)
    };

    // 1. Mismatched K2 append MUST bump mwo/ so K1 falls back canonically and marks Dirty.
    {
        let (k1, k2, alice) = setup();
        k2.append_memory_evidence(
            alice.clone(),
            "k2-append",
            vec![ev_record("s1", "a-k2", "from k2", 20)],
        )
        .unwrap();

        let before = k1.memory_identity_metrics();
        let replay = k1
            .append_memory_evidence(
                alice.clone(),
                "k2-dup-check",
                vec![ev_record("s1", "a-k2", "from k2", 20)],
            )
            .unwrap();
        assert_eq!(replay.inserted, 0);
        assert_eq!(replay.deduplicated, 1);
        assert!(
            k1.memory_identity_metrics().canonical_scans > before.canonical_scans,
            "mismatched K2 append must invalidate K1 Active projection"
        );
        k1.append_memory_evidence(
            alice.clone(),
            "k1-after-k2",
            vec![ev_record("s1", "a-after", "after k2", 30)],
        )
        .unwrap();
        let meta = k1.memory_identity_shadow_meta(&alice, 1, &KEY_V1).unwrap();
        assert_eq!(meta.phase, IndexPhase::Dirty);
        assert_eq!(meta.verified_at_head, 0);
    }

    // 2. Mismatched K2 tombstone MUST bump mwo/ so K1 falls back canonically.
    {
        use sha2::{Digest, Sha256};
        let (k1, k2, alice) = setup();
        let ev_key = format!(
            "{:x}",
            Sha256::digest(serde_json::json!([1, "s1", "a1"]).to_string().as_bytes())
        );
        let koid = k1
            .lookup_memory_identity_with_fallback(
                &alice,
                aikoql_kernel::transaction::kernel::MemoryRecordClass::Evidence,
                &ev_key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .unwrap();
        k2.forget(&alice, &koid, ForgetMode::Tombstone, None, None)
            .unwrap();
        let before = k1.memory_identity_metrics();
        k1.append_memory_evidence(
            alice.clone(),
            "k1-after-k2-tombstone",
            vec![ev_record("s1", "a2", "after tombstone", 30)],
        )
        .unwrap();
        assert!(
            k1.memory_identity_metrics().canonical_scans > before.canonical_scans,
            "mismatched K2 tombstone must invalidate K1 Active projection"
        );
    }

    // 3. Mismatched K2 erase MUST bump mwo/ so K1 falls back canonically.
    {
        use sha2::{Digest, Sha256};
        let (k1, k2, alice) = setup();
        let ev_key = format!(
            "{:x}",
            Sha256::digest(serde_json::json!([1, "s1", "a1"]).to_string().as_bytes())
        );
        let koid = k1
            .lookup_memory_identity_with_fallback(
                &alice,
                aikoql_kernel::transaction::kernel::MemoryRecordClass::Evidence,
                &ev_key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .unwrap();
        k2.forget(&alice, &koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(k2.has_pending_memory_erases().unwrap());
        let before = k1.memory_identity_metrics();
        k1.append_memory_evidence(
            alice.clone(),
            "k1-after-k2-erase",
            vec![ev_record("s1", "a2", "after erase", 30)],
        )
        .unwrap();
        assert!(
            k1.memory_identity_metrics().canonical_scans > before.canonical_scans,
            "mismatched K2 erase must invalidate K1 Active projection"
        );
    }
}
