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

use aikoql_kernel::transaction::kernel::{IndexPhase, MemoryScopeKeyConfig, MEMORY_EVIDENCE_TYPE};
use aikoql_kernel::{
    Evidence, EvidenceMethod, ForgetMode, KError, Kernel, ManualClock, MemoryEvidenceRecord,
    Subject,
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
    use std::sync::atomic::{AtomicU64, Ordering};
    static CLOCK_MS: AtomicU64 = AtomicU64::new(10_000);
    let now_ms = CLOCK_MS.fetch_add(10_000, Ordering::SeqCst);
    let cfg = Config::new(path.to_path_buf());
    let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
    let k = Kernel::open(engine, Arc::new(ManualClock::new(now_ms)), 42).unwrap();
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

#[test]
fn erase_recovery_cursor_survives_storage_v2_restart() {
    use aikoql_kernel::transaction::kernel::EraseRecoveryBudget;

    let dir = TempDb::new("erase-recovery");
    let a = alice();

    // 1. Seed multiple records on disk, build, verify, promote to Active, and erase E4
    //    via an unconfigured handle (creates durable mu/ obligation).
    {
        let k = open_v2_kernel(dir.path(), true);
        let batch: Vec<_> = (0..8)
            .map(|i| rec("s1", &format!("r-{i}"), &format!("payload-{i}")))
            .collect();
        k.append_memory_evidence(a.clone(), "er-seed", batch)
            .unwrap();
        k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
        assert!(ver.is_clean());
        k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
            .unwrap();
    }

    let target_koid = {
        let k_un = open_v2_kernel(dir.path(), false);
        use sha2::Digest as _;
        let ev_payload = serde_json::json!([1, "s1", "r-4"]).to_string();
        let ev_key = format!("{:x}", sha2::Sha256::digest(ev_payload.as_bytes()));
        let koid = k_un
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
        k_un.forget(&a, &koid, ForgetMode::Erase, None, None)
            .unwrap();
        assert!(k_un.has_pending_memory_erases().unwrap());
        koid
    };

    // 2. Drop and reopen the real on-disk AikoqlStorageEngineV2 between every single
    //    max_rows = 1 recovery page until the obligation completes.
    let mut completed = false;
    let mut iterations = 0usize;
    for _ in 0..100 {
        iterations += 1;
        let k = open_v2_kernel(dir.path(), true);
        let report = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                max_obligations: 1,
                max_rows: 1,
            })
            .unwrap();
        if report.completed == 1 {
            assert!(!report.has_more);
            completed = true;
            break;
        }
        assert!(report.has_more);
        assert!(k.has_pending_memory_erases().unwrap());
    }
    assert!(
        completed,
        "disk-backed 1-row budget recovery must complete across reopens"
    );
    assert!(
        iterations > 1,
        "recovery must span multiple disk-backed reopen iterations"
    );

    // 3. Reopen from disk and confirm obligation is cleared and target KOID is gone.
    let reopened = open_v2_kernel(dir.path(), true);
    assert!(!reopened.has_pending_memory_erases().unwrap());
    assert!(reopened.get(a, &target_koid).is_err());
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
