//! Real on-disk Storage V2 durable restart integration test for P0·3D
//! controlled live activation (`memory_evidence::activation`).
//!
//! Lives in `aikoql-runtime` because `aikoql-kernel` does not depend on
//! `aikoql-storage-v2` (acyclic DAG). Exercises real `AikoqlStorageEngineV2`
//! drop + reopen from disk across:
//! - opt-in `with_memory_scope_key`, build, verify, promote to `Active`,
//! - zero-canonical-scan `Active` append & replay across durable reopen,
//! - opt-out reopen write advancing journal past `verified_at_head` (R11-01):
//!   subsequent configured reopen MUST fall back canonically, refuse duplicates,
//!   and mark the stale projection `Dirty` rather than re-certifying it,
//! - rebuild -> verify -> `Active` -> tombstone -> erase -> reopen parity.

use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
use aikoql_kernel::transaction::kernel::{IndexPhase, MemoryScopeKeyConfig, MEMORY_EVIDENCE_TYPE};
use aikoql_kernel::{
    Evidence, EvidenceMethod, ForgetMode, KError, Kernel, ManualClock, MemoryEvidenceRecord,
    Subject, KOID,
};
use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::AikoqlStorageEngineV2;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const KEY_V1: [u8; 32] = *b"v2-active-domain-key-v1-01234567";

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aikoql-activation-v2-restart-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_v2_kernel(path: &Path, with_key: bool) -> Kernel {
    let store =
        Arc::new(AikoqlStorageEngineV2::open_with_config(Config::new(path.to_path_buf())).unwrap());
    kernel_on_v2(store, with_key)
}

fn kernel_on_v2(store: Arc<AikoqlStorageEngineV2>, with_key: bool) -> Kernel {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK_MS: AtomicU64 = AtomicU64::new(10_000);
    let now_ms = CLOCK_MS.fetch_add(10_000, Ordering::SeqCst);
    let k = Kernel::open(store, Arc::new(ManualClock::new(now_ms)), 42).unwrap();
    if with_key {
        k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
    } else {
        k
    }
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
fn active_memory_identity_index_survives_storage_v2_restart_and_opt_out_gap() {
    let dir = TempDb::new("active-lifecycle");
    let a = alice();

    // 1. Seed, build, verify, promote to Active, and append E2 with zero canonical scans.
    {
        let k = open_v2_kernel(dir.path(), true);
        k.append_memory_evidence(a.clone(), "b1", vec![rec("s1", "e1", "seed")])
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(ver.is_clean());
        let active = k
            .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        assert_eq!(active.phase, IndexPhase::Active);

        let before = k.memory_identity_metrics();
        let res = k
            .append_memory_evidence(a.clone(), "b2", vec![rec("s1", "e2", "active write")])
            .unwrap();
        let after = k.memory_identity_metrics();
        assert_eq!(res.inserted, 1);
        assert_eq!(after.canonical_scans - before.canonical_scans, 0);
        assert!(after.indexed_probes > before.indexed_probes);
    }

    // 2. Reopen WITH key: Active replay & append stay zero-scan.
    {
        let k = open_v2_kernel(dir.path(), true);
        let before = k.memory_identity_metrics();
        let replay = k
            .append_memory_evidence(
                a.clone(),
                "b2-replay",
                vec![rec("s1", "e2", "active write")],
            )
            .unwrap();
        assert_eq!(replay.inserted, 0);
        assert_eq!(replay.deduplicated, 1);
        let e3 = k
            .append_memory_evidence(a.clone(), "b3", vec![rec("s1", "e3", "post-restart")])
            .unwrap();
        assert_eq!(e3.inserted, 1);
        let after = k.memory_identity_metrics();
        assert_eq!(after.canonical_scans - before.canonical_scans, 0);
        assert!(k
            .verify_memory_identity_shadow(&a, 1, &KEY_V1)
            .unwrap()
            .is_clean());
    }

    // 3. Reopen WITHOUT scope key and append E4 (creates R11-01 maintenance gap).
    {
        let k = open_v2_kernel(dir.path(), false);
        let res = k
            .append_memory_evidence(a.clone(), "b4-opt-out", vec![rec("s1", "e4", "opt-out")])
            .unwrap();
        assert_eq!(res.inserted, 1);
    }

    // 4. Reopen WITH key: replay E4 MUST fall back canonically (no duplicate!) and
    //    appending E5 MUST mark the stale projection Dirty (never re-certify).
    {
        let k = open_v2_kernel(dir.path(), true);
        let before = k.memory_identity_metrics();
        let replay = k
            .append_memory_evidence(a.clone(), "b4-dup-check", vec![rec("s1", "e4", "opt-out")])
            .unwrap();
        assert_eq!(replay.inserted, 0);
        assert_eq!(replay.deduplicated, 1);
        assert!(k.memory_identity_metrics().canonical_scans > before.canonical_scans);

        k.append_memory_evidence(a.clone(), "b5", vec![rec("s1", "e5", "after gap")])
            .unwrap();
        let meta = k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap();
        assert_eq!(meta.phase, IndexPhase::Dirty);
        assert_eq!(meta.verified_at_head, 0);
    }

    // 5. Rebuild, verify, promote back to Active, tombstone + erase E1, then reopen & verify.
    {
        let k = open_v2_kernel(dir.path(), true);
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(ver.is_clean());
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
        use sha2::Digest as _;
        let ev_payload = serde_json::json!([1, "s1", "e1"]).to_string();
        let ev_key = format!("{:x}", sha2::Sha256::digest(ev_payload.as_bytes()));
        let koid = k
            .lookup_memory_identity_with_fallback(
                &a,
                aikoql_kernel::transaction::kernel::MemoryRecordClass::Evidence,
                &ev_key,
                1,
                &KEY_V1,
            )
            .unwrap()
            .koid
            .unwrap();
        k.forget(&a, &koid, ForgetMode::Tombstone, None, None)
            .unwrap();
        assert_eq!(
            k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap().phase,
            IndexPhase::Dirty
        );
        k.forget(&a, &koid, ForgetMode::Erase, None, None).unwrap();
    }

    {
        let k = open_v2_kernel(dir.path(), true);
        // After rebuild & verify post-erase, parity is clean with 4 remaining evidence rows.
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(ver.is_clean(), "post-erase v2 parity failed: {ver:?}");
        assert_eq!(ver.evidence.canonical_count, 4);
        assert_eq!(ver.evidence.indexed_count, 4);
    }
}

// Pin the V1 posting key envelope without exposing kernel-private fixture builders.
fn posting_keys(scope: &[u8], generation: u64, koid: KOID, time: u64) -> [Vec<u8>; 3] {
    [b"mt/".as_slice(), b"mte/", b"mp/"].map(|prefix| {
        let mut key = prefix.to_vec();
        key.push(1);
        key.extend_from_slice(&generation.to_be_bytes());
        key.extend_from_slice(scope);
        if prefix != b"mp/" {
            key.extend_from_slice(&[7; 32]);
            key.extend_from_slice(&time.to_be_bytes());
        }
        key.extend_from_slice(koid.as_bytes());
        key
    })
}

#[test]
fn erase_recovery_cursor_survives_storage_v2_restart() {
    use aikoql_kernel::transaction::kernel::{EraseRecoveryBudget, MemoryRecordClass};
    use sha2::Digest as _;
    use std::collections::BTreeSet;

    const CURSOR: &[u8] = b"mup/";

    let dir = TempDb::new("erase-recovery");
    let owner = alice();
    let open = |fail_next| {
        let mut cfg = Config::new(dir.path().to_path_buf());
        cfg.wal_fail_next = fail_next;
        let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
        (kernel_on_v2(engine.clone(), false), engine)
    };
    let (target, target_keys, live_keys) = {
        let (unconfigured, engine) = open(false);
        let configured = unconfigured
            .clone_handle()
            .with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap());
        configured
            .append_memory_evidence(
                owner.clone(),
                "er-seed",
                vec![rec("s1", "live", "live"), rec("s1", "erase", "erase")],
            )
            .unwrap();
        configured
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        let ver = configured
            .verify_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        configured
            .promote_memory_identity_index(&owner, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();

        let lookup = |event_id| {
            let payload = serde_json::json!([1, "s1", event_id]).to_string();
            let key = format!("{:x}", sha2::Sha256::digest(payload.as_bytes()));
            configured
                .lookup_memory_identity_with_fallback(
                    &owner,
                    MemoryRecordClass::Evidence,
                    &key,
                    1,
                    &KEY_V1,
                )
                .unwrap()
                .koid
                .unwrap()
        };
        let target = lookup("erase");
        let live = lookup("live");
        let meta = engine.scan(b"mm/").unwrap();
        assert_eq!(meta.len(), 1);
        let scope = meta[0].0.strip_prefix(b"mm/\x01").unwrap();
        assert_eq!(scope.len(), 36);
        let target_keys = posting_keys(scope, ver.generation, target, 2);
        let live_keys = posting_keys(scope, ver.generation, live, 1);
        let mut fixtures = WriteBatch::new();
        for key in target_keys.iter().chain(&live_keys) {
            fixtures.put(key.clone(), Vec::new());
        }
        engine.write_batch(&fixtures).unwrap();
        unconfigured
            .forget(&owner, &target, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(unconfigured.has_pending_memory_erases().unwrap());
        (target, target_keys, live_keys)
    };
    let obligation = [b"mu/".as_slice(), target.as_bytes()].concat();
    let budget = EraseRecoveryBudget {
        max_obligations: 1,
        max_rows: 1,
    };
    let mut phases = BTreeSet::new();
    let mut completed = false;
    for _ in 0..100 {
        let (kernel, engine) = open(false);
        let report = kernel.reconcile_unconfigured_memory_erases(budget).unwrap();
        if report.completed == 1 {
            assert!(!report.has_more);
            completed = true;
            break;
        }
        assert!(report.has_more);
        assert!(kernel.has_pending_memory_erases().unwrap());
        let cursor = engine.get(CURSOR).unwrap().unwrap();
        assert_eq!(cursor[0], 1);
        if phases.insert(cursor[1]) && cursor[1] == 3 {
            // The next page deletes the target chronological row and advances the cursor.
            drop(kernel);
            drop(engine);
            {
                let (kernel, engine) = open(true);
                assert!(engine.get(&target_keys[0]).unwrap().is_some());
                let err = kernel
                    .reconcile_unconfigured_memory_erases(budget)
                    .unwrap_err();
                assert!(
                    matches!(err, KError::Store(message) if message.contains("injected WAL append failure"))
                );
            }
            let (_, engine) = open(false);
            assert_eq!(engine.get(CURSOR).unwrap(), Some(cursor));
            assert!(engine.get(&target_keys[0]).unwrap().is_some());
            assert!(engine.get(&obligation).unwrap().is_some());
        }
    }
    assert!([3, 4, 5].into_iter().all(|phase| phases.contains(&phase)));
    assert!(
        completed,
        "posting recovery must finish across disk reopens"
    );

    let (reopened, engine) = open(false);
    assert!(!reopened.has_pending_memory_erases().unwrap());
    assert!(reopened.get(owner, &target).is_err());
    assert!(engine.get(CURSOR).unwrap().is_none());
    for key in target_keys {
        assert!(engine.get(&key).unwrap().is_none());
    }
    for key in live_keys {
        assert!(engine.get(&key).unwrap().is_some());
    }
}

#[test]
fn scoped_cleanup_resumes_on_disk_after_a_durable_page_loses_its_ack() {
    let dir = TempDb::new("scoped-cleanup");
    let owner = alice();
    let open = || {
        let config = Config::new(dir.path().to_path_buf());
        let store = Arc::new(AikoqlStorageEngineV2::open_with_config(config).unwrap());
        (kernel_on_v2(store.clone(), true), store)
    };
    let (marker, target_keys) = {
        let (kernel, store) = open();
        kernel
            .append_memory_evidence(
                owner.clone(),
                "scoped",
                vec![rec("source", "erase", "erase")],
            )
            .unwrap();
        let meta = kernel
            .build_memory_identity_shadow(&owner, 1, &KEY_V1)
            .unwrap();
        let [metadata]: [_; 1] = store.scan(b"mm/").unwrap().try_into().unwrap();
        let scope = metadata.0.strip_prefix(b"mm/\x01").unwrap();
        let marker = [b"mx/".as_slice(), scope].concat();
        let posting: Vec<_> = (0u128..300)
            .flat_map(|id| posting_keys(scope, meta.generation, KOID(id.to_be_bytes()), 1))
            .collect();
        let mut fixture = WriteBatch::new();
        fixture.put(marker.clone(), vec![1]);
        for key in &posting {
            fixture.put(key.clone(), Vec::new());
        }
        store.write_batch(&fixture).unwrap();

        // The adapter reports the acknowledgement failure after persisting the reverse page.
        let reverse_before = store.scan(b"mr/").unwrap().len();
        assert!(reverse_before > 0);
        store.db().set_commit_gate(Box::new(
            |_| Err("cleanup page acknowledgement lost".into()),
        ));
        let err = kernel
            .reconcile_memory_identity_cleanup(&owner)
            .unwrap_err();
        assert!(
            matches!(err, KError::Store(message) if message.contains("cleanup page acknowledgement lost"))
        );
        (marker, posting)
    };
    let (kernel, store) = open();
    assert!(store.scan(b"mr/").unwrap().is_empty());
    let saved = store.get(&marker).unwrap().unwrap();
    assert_eq!(saved[0], 2);
    assert!(store.get(&target_keys[0]).unwrap().is_some());
    let last_chronological = target_keys
        .iter()
        .rev()
        .find(|key| key.starts_with(b"mt/"))
        .unwrap();
    let mut skipped: serde_json::Value = serde_json::from_slice(&saved[1..]).unwrap();
    skipped["family"] = serde_json::json!(3);
    skipped["after"] = serde_json::json!(last_chronological);
    let mut encoded = vec![2];
    serde_json::to_writer(&mut encoded, &skipped).unwrap();
    let mut fixture = WriteBatch::new();
    fixture.put(marker.clone(), encoded);
    store.write_batch(&fixture).unwrap();
    drop(kernel);
    drop(store);

    let (kernel, store) = open();
    assert!(matches!(
        kernel.reconcile_memory_identity_cleanup(&owner),
        Err(KError::Codec(_))
    ));
    drop(kernel);
    drop(store);

    let (kernel, store) = open();
    assert!(store.get(&marker).unwrap().is_some());
    assert!(store.get(&target_keys[0]).unwrap().is_some());
    let mut repair = WriteBatch::new();
    repair.put(marker.clone(), saved);
    store.write_batch(&repair).unwrap();
    assert!(kernel.reconcile_memory_identity_cleanup(&owner).unwrap());
    drop(kernel);
    drop(store);

    let (kernel, store) = open();
    assert!(!kernel.reconcile_memory_identity_cleanup(&owner).unwrap());
    assert!(store.get(&marker).unwrap().is_none());
    for key in target_keys {
        assert!(store.get(&key).unwrap().is_none());
    }
}

#[test]
fn storage_v2_reopens_policy_committed_without_replication_ack() {
    let dir = TempDb::new("auth-without-ack");
    let store = Arc::new(
        AikoqlStorageEngineV2::open_with_config(Config::new(dir.path().to_path_buf())).unwrap(),
    );
    let k = Kernel::open(store.clone(), Arc::new(ManualClock::new(10_000)), 42).unwrap();
    let alice = alice();
    k.append_memory_evidence(alice.clone(), "seed", vec![rec("s", "e1", "ok")])
        .unwrap();
    let before = k.journal_head().unwrap().0;
    store
        .db()
        .set_commit_gate(Box::new(|_| Err("replica did not acknowledge".into())));

    let err = k
        .deploy_policy(
            "deny-alice",
            "deny",
            "alice",
            "write",
            MEMORY_EVIDENCE_TYPE,
            None,
            &Subject::with_roles("root", &["admin"]),
        )
        .unwrap_err();
    assert!(
        matches!(err, KError::Store(s) if s.contains("not replicated: replica did not acknowledge"))
    );
    let committed = k.journal_head().unwrap();
    assert_eq!(committed.0, before + 1);
    let attempt = |kernel: &Kernel| {
        let err = kernel
            .append_memory_evidence(alice.clone(), "deny", vec![rec("s", "e2", "blocked")])
            .unwrap_err();
        assert!(matches!(err, KError::AccessDenied { .. }));
        assert_eq!(kernel.journal_head().unwrap(), committed);
    };
    attempt(&k);
    drop(k);
    drop(store);
    attempt(&open_v2_kernel(dir.path(), false));
}
