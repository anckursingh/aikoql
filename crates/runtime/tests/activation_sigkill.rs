//! Abrupt subprocess kill (`child.kill()` / `SIGKILL`) recovery tests for
//! P0·3 live activation and bounded erase recovery on real on-disk
//! `AikoqlStorageEngineV2`.
//!
//! Uses `Command::new(std::env::current_exe())` + `Command::env(...)` (no
//! `std::env::set_var`) so the child process holds `AikoqlStorageEngineV2`
//! open without running `Drop` when terminated by the OS.

use aikoql_kernel::transaction::kernel::{
    EraseRecoveryBudget, IndexPhase, MemoryRecordClass, MemoryScopeKeyConfig,
};
use aikoql_kernel::{
    Evidence, EvidenceMethod, ForgetMode, Kernel, ManualClock, MemoryEvidenceRecord, Subject,
};
use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::AikoqlStorageEngineV2;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const KEY_V1: [u8; 32] = *b"v2-sigkill-dom-key-v1-0123456789";
const ENV_DB_DIR: &str = "AIKOQL_SIGKILL_TEST_DB_DIR";
const ENV_ROLE: &str = "AIKOQL_SIGKILL_TEST_ROLE";
const ENV_TARGET_FILE: &str = "AIKOQL_SIGKILL_TEST_TARGET";

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aikoql-activation-sigkill-{label}-{}-{nanos}",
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

fn open_v2_kernel(path: &Path, with_key: bool, clock_ms: u64) -> Kernel {
    let cfg = Config::new(path.to_path_buf());
    let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
    let k = Kernel::open(engine, Arc::new(ManualClock::new(clock_ms)), 42).unwrap();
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

fn rec(source: &str, event_id: &str, content: &str, ts_ms: u64) -> MemoryEvidenceRecord {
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

fn wait_for_line(reader: &mut BufReader<impl std::io::Read>, expected: &str) {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read child stdout");
        assert!(n > 0, "child exited before emitting {expected:?}");
        if line.trim() == expected {
            return;
        }
    }
}

#[test]
fn sigkill_during_active_append_preserves_index_parity() {
    if let (Ok(db_dir), Ok(role)) = (std::env::var(ENV_DB_DIR), std::env::var(ENV_ROLE)) {
        if role == "active-writer" {
            let k = open_v2_kernel(Path::new(&db_dir), true, 10_000);
            let a = alice();
            let seed: Vec<_> = (0..4)
                .map(|i| {
                    rec(
                        "s1",
                        &format!("seed-{i}"),
                        &format!("seed payload {i}"),
                        10 + i,
                    )
                })
                .collect();
            k.append_memory_evidence(a.clone(), "seed", seed).unwrap();
            k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
            assert!(ver.is_clean());
            k.promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
                .unwrap();

            let mut out = std::io::stdout().lock();
            writeln!(out, "READY").unwrap();
            out.flush().unwrap();

            for b in 0..10_000u64 {
                let items = vec![rec(
                    "s1",
                    &format!("live-{b}"),
                    &format!("live payload {b}"),
                    1000 + b,
                )];
                k.append_memory_evidence(a.clone(), &format!("live-b-{b}"), items)
                    .unwrap();
                if b == 5 {
                    writeln!(out, "BATCHED").unwrap();
                    out.flush().unwrap();
                }
            }
            return;
        }
    }

    let dir = TempDb::new("active-writer");
    let exe = std::env::current_exe().expect("current test exe");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "sigkill_during_active_append_preserves_index_parity",
            "--nocapture",
        ])
        .env(ENV_DB_DIR, dir.path())
        .env(ENV_ROLE, "active-writer")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child");

    let mut reader = BufReader::new(child.stdout.take().expect("child stdout"));
    wait_for_line(&mut reader, "READY");
    wait_for_line(&mut reader, "BATCHED");

    // Abrupt OS termination while the child is actively appending with no Drop.
    child.kill().expect("kill child");
    let _ = child.wait();

    // Reopen real Storage V2 from disk and verify atomic WAL replay + index parity.
    let k = open_v2_kernel(dir.path(), true, 50_000);
    let a = alice();
    let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
    assert!(
        ver.is_clean(),
        "Active index parity must hold after abrupt SIGKILL: {ver:?}"
    );
    assert!(
        ver.evidence.canonical_count >= 10,
        "at least 4 seeded + 6 flushed live records must survive WAL replay: {}",
        ver.evidence.canonical_count
    );

    // Replaying a seeded event must deduplicate rather than insert a duplicate.
    let replay = k
        .append_memory_evidence(
            a.clone(),
            "seed-replay-after-kill",
            vec![rec("s1", "seed-0", "seed payload 0", 10)],
        )
        .unwrap();
    assert_eq!(replay.inserted, 0);
    assert_eq!(replay.deduplicated, 1);
}

#[test]
fn sigkill_with_pending_mu_and_mup_recovers_completely() {
    if let (Ok(db_dir), Ok(role)) = (std::env::var(ENV_DB_DIR), std::env::var(ENV_ROLE)) {
        if role == "pending-recovery" {
            let path = Path::new(&db_dir);
            let a = alice();
            let target_file = std::env::var(ENV_TARGET_FILE).expect("target file env");

            {
                let k = open_v2_kernel(path, true, 10_000);
                let batch: Vec<_> = (0..8)
                    .map(|i| rec("s1", &format!("r-{i}"), &format!("payload-{i}"), 10 + i))
                    .collect();
                k.append_memory_evidence(a.clone(), "seed", batch).unwrap();
                k.build_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
                let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
                assert!(ver.is_clean());
                k.promote_memory_identity_index(
                    &a,
                    ver.generation,
                    ver.revision,
                    IndexPhase::Active,
                )
                .unwrap();
            }

            let target_koid = {
                let k_un = open_v2_kernel(path, false, 20_000);
                let ev_key = event_identity_key("s1", "r-4");
                let koid = k_un
                    .lookup_memory_identity_with_fallback(
                        &a,
                        MemoryRecordClass::Evidence,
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
            std::fs::write(&target_file, target_koid.to_hex()).unwrap();

            // Hold Storage V2 open with a partial recovery page (mup/ persisted on disk)
            // until the parent kills this process abruptly.
            let k_cfg = open_v2_kernel(path, true, 30_000);
            let p1 = k_cfg
                .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                    max_obligations: 1,
                    max_rows: 1,
                })
                .unwrap();
            assert!(p1.has_more);
            assert!(k_cfg.has_pending_memory_erases().unwrap());

            let mut out = std::io::stdout().lock();
            writeln!(out, "CURSOR_READY").unwrap();
            out.flush().unwrap();

            std::thread::sleep(std::time::Duration::from_secs(60));
            return;
        }
    }

    let dir = TempDb::new("pending-recovery");
    let target_file = dir.path().join("target_koid.txt");
    let exe = std::env::current_exe().expect("current test exe");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "sigkill_with_pending_mu_and_mup_recovers_completely",
            "--nocapture",
        ])
        .env(ENV_DB_DIR, dir.path())
        .env(ENV_ROLE, "pending-recovery")
        .env(ENV_TARGET_FILE, &target_file)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child");

    let mut reader = BufReader::new(child.stdout.take().expect("child stdout"));
    wait_for_line(&mut reader, "CURSOR_READY");

    // Abrupt OS termination while Storage V2 is open with durable mu/ + mup/ state.
    child.kill().expect("kill child");
    let _ = child.wait();

    let target_hex = std::fs::read_to_string(&target_file).expect("read target koid");
    let target_koid = aikoql_kernel::KOID::from_hex(target_hex.trim()).expect("parse target koid");

    // Reopen from disk: obligation must still be pending and erased target must remain gone.
    let k = open_v2_kernel(dir.path(), true, 40_000);
    let a = alice();
    assert!(k.has_pending_memory_erases().unwrap());
    assert!(k.get(a.clone(), &target_koid).is_err());

    let mut total_completed = 0usize;
    let mut pages = 0usize;
    for _ in 0..100 {
        pages += 1;
        let report = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                max_obligations: 1,
                max_rows: 1,
            })
            .unwrap();
        total_completed += report.completed;
        if !report.has_more {
            break;
        }
    }
    assert_eq!(total_completed, 1);
    assert!(
        pages > 1,
        "expected multi-page resume from persisted mup/ cursor"
    );
    assert!(!k.has_pending_memory_erases().unwrap());

    // Final clean reopen + rebuild + parity verification (7 surviving records).
    drop(k);
    let reopened = open_v2_kernel(dir.path(), true, 50_000);
    assert!(!reopened.has_pending_memory_erases().unwrap());
    reopened
        .build_memory_identity_shadow(&a, 1, &KEY_V1)
        .unwrap();
    let ver = reopened
        .verify_memory_identity_shadow(&a, 1, &KEY_V1)
        .unwrap();
    assert!(
        ver.is_clean(),
        "post-SIGKILL recovery parity failed: {ver:?}"
    );
    assert_eq!(ver.evidence.canonical_count, 7);
    assert_eq!(ver.evidence.indexed_count, 7);
}
