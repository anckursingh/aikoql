//! P0·3E activation hardening integration tests.
//!
//! Covers the three runtime verification gaps deferred from PR #123:
//! 1. Multi-threaded concurrent appends, deduplicated replays, conflicting
//!    replays, and hard erases on a live `IndexPhase::Active` projection.
//! 2. Protected-mode equivalence (ACL write deny + property read masking)
//!    between canonical mode and `Active` indexed mode — both when the policy
//!    predates promotion and when a new policy is added after promotion.
//! 3. 1,000-record structural metric comparison (20 x 50-record batches):
//!    canonical scans vs. `Active` zero-scan indexed probes.

use aikoql_kernel::knowledge::kom::{Metadata, Value};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::transaction::kernel::{
    IndexPhase, MemoryRecordClass, MemoryScopeKeyConfig, MEMORY_EVIDENCE_TYPE,
};
use aikoql_kernel::{
    Evidence, EvidenceMethod, ForgetMode, Kernel, ManualClock, MemoryEvidenceQuery,
    MemoryEvidenceRecord, MemoryVector, RememberRequest, Subject,
};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Barrier};

const KEY_V1: [u8; 32] = *b"hardening-domain-key-v1-01234567";

fn alice() -> Subject {
    let mut s = Subject::new("alice");
    s.roles = vec!["agent".into()];
    s.tenant = Some("tenant-a".into());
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

fn event_identity_key(source: &str, event_id: &str) -> String {
    let payload = serde_json::json!([1, source, event_id]).to_string();
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

fn install_deny_policy(k: &Kernel, principal: &str, action: &str, hidden_prop: Option<&str>) {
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
        ("name", "activation-hardening-policy"),
        ("effect", "deny"),
        ("principal", principal),
        ("action", action),
        ("resource_type", MEMORY_EVIDENCE_TYPE),
    ] {
        req.properties
            .insert(name.into(), Value::Text(value.into()));
    }
    if let Some(prop) = hidden_prop {
        req.properties.insert(
            "properties".into(),
            Value::List(vec![Value::Text(prop.into())]),
        );
    }
    k.remember(req).unwrap();
}

fn open_active_kernel() -> (Kernel, Subject) {
    let k = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(100_000)),
        17,
    )
    .unwrap()
    .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
    let a = alice();
    (k, a)
}

fn promote_active(k: &Kernel, owner: &Subject) {
    k.build_memory_identity_shadow(owner, 1, &KEY_V1).unwrap();
    let ver = k.verify_memory_identity_shadow(owner, 1, &KEY_V1).unwrap();
    assert!(
        ver.is_clean(),
        "expected clean shadow before promotion: {ver:?}"
    );
    let active = k
        .promote_memory_identity_index(owner, ver.generation, ver.revision, IndexPhase::Active)
        .unwrap();
    assert_eq!(active.phase, IndexPhase::Active);
}

#[test]
fn active_concurrent_appends_replays_and_erases_preserve_parity() {
    let (k, a) = open_active_kernel();

    // Seed 4 victim events and promote to Active before starting concurrent workers.
    let victims: Vec<_> = (0..4)
        .map(|i| {
            ev_record(
                "src-victim",
                &format!("v-{i}"),
                &format!("victim payload {i}"),
                10 + i,
            )
        })
        .collect();
    k.append_memory_evidence(a.clone(), "seed-victims", victims)
        .unwrap();
    promote_active(&k, &a);

    let victim_koids: Vec<_> = (0..4)
        .map(|i| {
            let key = event_identity_key("src-victim", &format!("v-{i}"));
            k.lookup_memory_identity_with_fallback(
                &a,
                MemoryRecordClass::Evidence,
                &key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .expect("seeded victim must be indexed")
        })
        .collect();

    // Spawn 8 workers via clone_handle():
    // - 6 writers append 5 unique events + 1 shared overlapping event + 1 replay of v-0
    // - 2 erasers hard-erase v-1..=v-3
    let shared = ev_record("src-conc", "shared-ev", "shared concurrent fact", 500);
    let barrier = Arc::new(Barrier::new(8));

    let mut writer_handles = Vec::new();
    for t in 0..6u64 {
        let kh = k.clone_handle();
        let owner = a.clone();
        let bar = Arc::clone(&barrier);
        let sh = shared.clone();
        writer_handles.push(std::thread::spawn(move || {
            bar.wait();
            let mut batch = Vec::with_capacity(6);
            batch.push(sh);
            for j in 0..5u64 {
                batch.push(ev_record(
                    "src-conc",
                    &format!("w-{t}-{j}"),
                    &format!("worker {t} item {j}"),
                    1000 + t * 10 + j,
                ));
            }
            kh.append_memory_evidence(owner, &format!("wb-{t}"), batch)
        }));
    }

    let mut eraser_handles = Vec::new();
    for (idx, koids) in [
        vec![victim_koids[1], victim_koids[2]],
        vec![victim_koids[3]],
    ]
    .into_iter()
    .enumerate()
    {
        let kh = k.clone_handle();
        let owner = a.clone();
        let bar = Arc::clone(&barrier);
        eraser_handles.push(std::thread::spawn(move || {
            bar.wait();
            for koid in koids {
                kh.forget(&owner, &koid, ForgetMode::Erase, None, None)
                    .unwrap();
            }
            idx
        }));
    }

    let mut inserted = 0usize;
    let mut deduped = 0usize;
    for h in writer_handles {
        let res = h
            .join()
            .unwrap()
            .expect("concurrent active append must succeed");
        inserted += res.inserted;
        deduped += res.deduplicated;
    }
    for h in eraser_handles {
        h.join().unwrap();
    }

    // 6 writers * 5 unique = 30 unique + 1 shared = 31 inserted, 5 deduped.
    assert_eq!(inserted, 31);
    assert_eq!(deduped, 5);

    // Conflicting replay of the shared event must still fail loudly.
    let tampered = ev_record("src-conc", "shared-ev", "TAMPERED content", 500);
    assert!(k
        .append_memory_evidence(a.clone(), "conflict-batch", vec![tampered])
        .is_err());

    // None of the erased victims may be served.
    for (i, koid) in victim_koids.iter().enumerate().skip(1) {
        assert!(
            k.get(a.clone(), koid).is_err(),
            "erased victim v-{i} must be gone"
        );
    }

    // Rebuild & verify full canonical-vs-indexed parity:
    // 1 surviving victim (v-0) + 31 inserted = 32 live evidence records.
    k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
    let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
    assert!(ver.is_clean(), "post-concurrency parity failed: {ver:?}");
    assert_eq!(ver.evidence.canonical_count, 32);
    assert_eq!(ver.evidence.indexed_count, 32);
}

#[test]
fn active_protected_mode_acl_and_masking_match_canonical() {
    fn run_scenario(active: bool) -> (usize, usize, bool, bool, bool) {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(100_000)),
            23,
        )
        .unwrap();
        let k = if active {
            k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
        } else {
            k
        };
        let a = alice();

        let mut secret = ev_record("s", "first", "blue bicycle", 100);
        secret.entities = vec!["confidential-entity".into()];
        secret.vector = Some(MemoryVector {
            model: "model".into(),
            values: vec![1., 0.],
        });
        k.append_memory_evidence(a.clone(), "seed", vec![secret.clone()])
            .unwrap();

        install_deny_policy(&k, "alice", "read", Some("entities"));
        install_deny_policy(&k, "bob", "write", None);

        if active {
            promote_active(&k, &a);
        }

        // 1. Read masking must hide `entities` and suppress semantic & secret-entity queries.
        let hits = k
            .search_memory_evidence(
                a.clone(),
                &MemoryEvidenceQuery {
                    text: "blue bicycle".into(),
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        let entities_hidden = !hits[0].passages[0].properties.contains_key("entities");
        let semantic_hidden = hits[0].passages[0].semantic.is_none();
        let secret_empty = k
            .search_memory_evidence(
                a.clone(),
                &MemoryEvidenceQuery {
                    text: "confidential entity".into(),
                    limit: 5,
                    ..Default::default()
                },
            )
            .unwrap()
            .is_empty();

        // 2. Append with masked property must fail without advancing journal head.
        secret.event_id = Some("second".into());
        let h1 = k.journal_head().unwrap();
        assert!(k
            .append_memory_evidence(a.clone(), "denied-alice", vec![secret.clone()])
            .is_err());
        assert_eq!(k.journal_head().unwrap(), h1);

        // 3. Type-level write deny on Bob must fail without advancing journal head.
        let mut bob = Subject::new("bob");
        bob.roles = vec!["agent".into()];
        bob.tenant = Some("tenant-a".into());
        let h2 = k.journal_head().unwrap();
        assert!(k
            .append_memory_evidence(bob, "denied-bob", vec![secret])
            .is_err());
        assert_eq!(k.journal_head().unwrap(), h2);

        if active {
            assert!(k
                .verify_memory_identity_shadow(&a, 1, &KEY_V1)
                .unwrap()
                .is_clean());
        }

        let visible_count = k
            .search_memory_evidence(
                a.clone(),
                &MemoryEvidenceQuery {
                    text: "blue bicycle".into(),
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap()
            .len();

        (
            hits.len(),
            visible_count,
            entities_hidden,
            semantic_hidden,
            secret_empty,
        )
    }

    let canonical = run_scenario(false);
    let active = run_scenario(true);
    assert_eq!(active, canonical);
    assert_eq!(active, (1, 1, true, true, true));

    // Also verify a policy added *after* Active promotion is never bypassed.
    let (k, a) = open_active_kernel();
    k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "e1", "ok", 1)])
        .unwrap();
    promote_active(&k, &a);
    install_deny_policy(&k, "alice", "write", None);
    let h = k.journal_head().unwrap();
    assert!(k
        .append_memory_evidence(
            a.clone(),
            "after-deny",
            vec![ev_record("s", "e2", "blocked", 2)]
        )
        .is_err());
    assert_eq!(k.journal_head().unwrap(), h);
}

#[test]
fn active_1k_append_avoids_canonical_scans_vs_canonical_baseline() {
    const BATCHES: usize = 20;
    const BATCH_SIZE: usize = 50;

    fn run_1k(active: bool) -> (u64, u64) {
        let k = Kernel::open(
            Arc::new(MemoryEngine::new()),
            Arc::new(ManualClock::new(100_000)),
            31,
        )
        .unwrap();
        let k = if active {
            k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
        } else {
            k
        };
        let a = alice();

        k.append_memory_evidence(a.clone(), "seed", vec![ev_record("s", "seed-0", "init", 1)])
            .unwrap();
        if active {
            promote_active(&k, &a);
        }

        let before = k.memory_identity_metrics();
        let start = std::time::Instant::now();
        for b in 0..BATCHES {
            let batch: Vec<_> = (0..BATCH_SIZE)
                .map(|i| {
                    let id = b * BATCH_SIZE + i;
                    ev_record(
                        "s1k",
                        &format!("ev-{id}"),
                        &format!("record {id}"),
                        10 + id as u64,
                    )
                })
                .collect();
            let res = k
                .append_memory_evidence(a.clone(), &format!("batch-{b}"), batch)
                .unwrap();
            assert_eq!(res.inserted, BATCH_SIZE);
        }
        let elapsed = start.elapsed();
        let after = k.memory_identity_metrics();
        let scans = after.canonical_scans - before.canonical_scans;
        let probes = after.indexed_probes - before.indexed_probes;
        eprintln!(
            "1k append ({}): canonical_scans={scans}, indexed_probes={probes}, elapsed={elapsed:?}",
            if active { "active" } else { "canonical" }
        );
        if active {
            let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            assert!(ver.is_clean(), "1k active parity failed: {ver:?}");
            assert_eq!(
                ver.evidence.canonical_count,
                (1 + BATCHES * BATCH_SIZE) as u64
            );
        }
        (scans, probes)
    }

    let (canon_scans, canon_probes) = run_1k(false);
    let (active_scans, active_probes) = run_1k(true);

    assert!(canon_scans > 0, "canonical baseline must perform scans");
    assert_eq!(
        canon_probes, 0,
        "canonical baseline must not use indexed probes"
    );
    assert_eq!(
        active_scans, 0,
        "Active 1k append must perform zero canonical scans"
    );
    assert!(
        active_probes >= (BATCHES * BATCH_SIZE) as u64,
        "Active 1k append must probe the index for every record"
    );
}
