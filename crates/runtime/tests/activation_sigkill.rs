//! Abrupt subprocess kill (`child.kill()` / `SIGKILL`) recovery tests for
//! P0·3 live activation and bounded erase recovery on real on-disk
//! `AikoqlStorageEngineV2`.
//!
//! Uses `Command::new(std::env::current_exe())` + `Command::env(...)` (no
//! `std::env::set_var`) so the child process holds `AikoqlStorageEngineV2`
//! open without running `Drop` when terminated by the OS.
//!
//! Hardened per PR #125 Round 1 review:
//! - R1-01: verifies exact persisted `mup/` cursor bytes survive SIGKILL and
//!   that the first resumed page advances past that persisted cursor.
//! - R1-02: verifies `mup/` is cleared and all target `mr/` and `me/` derived
//!   keys are physically absent **before** rebuilding the shadow index.
//! - R1-03: verifies the recovered `Active` generation, phase, and watermark
//!   **before** calling `verify_memory_identity_shadow`, and verifies every
//!   acknowledged live write (`seed-0..3`, `live-0..5`) survives with its
//!   exact original KOID.
//! - R1-04: bounded `wait_for_line` timeout with child cleanup and checked
//!   termination status (`!status.success()`, `SIGKILL` on Unix).

use aikoql_kernel::knowledge::kom::KError;
use aikoql_kernel::storage::store::StorageEngine;
use aikoql_kernel::transaction::kernel::{
    EraseRecoveryBudget, IndexPhase, MemoryRecordClass, MemoryScopeKeyConfig,
};
use aikoql_kernel::{
    Evidence, EvidenceMethod, ForgetMode, Kernel, ManualClock, MemoryEvidenceRecord, Subject, KOID,
};
use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::AikoqlStorageEngineV2;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const KEY_V1: [u8; 32] = *b"v2-sigkill-dom-key-v1-0123456789";
const ENV_DB_DIR: &str = "AIKOQL_SIGKILL_TEST_DB_DIR";
const ENV_ROLE: &str = "AIKOQL_SIGKILL_TEST_ROLE";
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);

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

fn open_v2(path: &Path, with_key: bool, clock_ms: u64) -> (Kernel, Arc<AikoqlStorageEngineV2>) {
    let cfg = Config::new(path.to_path_buf());
    let engine = Arc::new(AikoqlStorageEngineV2::open_with_config(cfg).unwrap());
    let k = Kernel::open(engine.clone(), Arc::new(ManualClock::new(clock_ms)), 42).unwrap();
    let k = if with_key {
        k.with_memory_scope_key(MemoryScopeKeyConfig::new(1, KEY_V1).unwrap())
    } else {
        k
    };
    (k, engine)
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

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        write!(out, "{b:02x}").unwrap();
    }
    out
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(
        hex.len().is_multiple_of(2),
        "hex string must have even length"
    );
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex byte"))
        .collect()
}

fn spawn_line_reader(stdout: impl std::io::Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line.trim_end().to_string()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

fn wait_for_marker(rx: &mpsc::Receiver<String>, child: &mut Child, expected: &str) -> Vec<String> {
    let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
    let mut lines = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for child marker {expected:?} after {WAIT_TIMEOUT:?}");
        }
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                if line == expected {
                    return lines;
                }
                lines.push(line);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out waiting for child marker {expected:?} after {WAIT_TIMEOUT:?}");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                let status = child.wait().ok();
                panic!("child exited or closed stdout ({status:?}) before emitting {expected:?}");
            }
        }
    }
}

fn kill_and_assert_abrupt(child: &mut Child) {
    child.kill().expect("kill child");
    let status = child.wait().expect("wait killed child");
    assert!(
        !status.success(),
        "killed child must not report clean exit: {status:?}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "expected SIGKILL (9) on Unix, got: {status:?}"
        );
    }
}

fn lookup_event_koid(k: &Kernel, owner: &Subject, source: &str, event_id: &str) -> KOID {
    let ev_key = event_identity_key(source, event_id);
    k.lookup_memory_identity_with_fallback(owner, MemoryRecordClass::Evidence, &ev_key, 1, &KEY_V1)
        .unwrap()
        .koid
        .unwrap_or_else(|| panic!("expected KOID for {source}/{event_id}"))
}

#[test]
fn sigkill_during_active_append_preserves_index_parity() {
    if let (Ok(db_dir), Ok(role)) = (std::env::var(ENV_DB_DIR), std::env::var(ENV_ROLE)) {
        if role == "active-writer" {
            let (k, _engine) = open_v2(Path::new(&db_dir), true, 10_000);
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
            let promoted = k
                .promote_memory_identity_index(&a, ver.generation, ver.revision, IndexPhase::Active)
                .unwrap();

            let mut out = std::io::stdout().lock();
            writeln!(out, "GEN:{}", promoted.generation).unwrap();
            for i in 0..4 {
                let koid = lookup_event_koid(&k, &a, "s1", &format!("seed-{i}"));
                writeln!(out, "ACK:seed-{i}:{}", koid.to_hex()).unwrap();
            }
            writeln!(out, "READY").unwrap();
            out.flush().unwrap();

            for b in 0..10_000u64 {
                let event_id = format!("live-{b}");
                let items = vec![rec("s1", &event_id, &format!("live payload {b}"), 1000 + b)];
                k.append_memory_evidence(a.clone(), &format!("live-b-{b}"), items)
                    .unwrap();
                if b <= 5 {
                    let koid = lookup_event_koid(&k, &a, "s1", &event_id);
                    writeln!(out, "ACK:{event_id}:{}", koid.to_hex()).unwrap();
                }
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

    let rx = spawn_line_reader(child.stdout.take().expect("child stdout"));
    let ready_lines = wait_for_marker(&rx, &mut child, "READY");
    let batch_lines = wait_for_marker(&rx, &mut child, "BATCHED");

    // Abrupt OS termination while the child is actively appending with no Drop (R1-04).
    kill_and_assert_abrupt(&mut child);

    let mut saved_gen: Option<u64> = None;
    let mut acked: Vec<(String, KOID)> = Vec::new();
    for line in ready_lines.into_iter().chain(batch_lines) {
        if let Some(g) = line.strip_prefix("GEN:") {
            saved_gen = Some(g.parse().unwrap());
        } else if let Some(rest) = line.strip_prefix("ACK:") {
            let (ev, hex) = rest.split_once(':').unwrap();
            acked.push((ev.to_string(), KOID::from_hex(hex).unwrap()));
        }
    }
    let saved_gen = saved_gen.expect("child must report promoted generation");
    assert_eq!(acked.len(), 10, "expected 4 seeded + 6 live acked writes");

    // Reopen real Storage V2 from disk.
    let (k, _engine) = open_v2(dir.path(), true, 50_000);
    let a = alice();

    // R1-03: Inspect recovered Active metadata BEFORE calling verify_memory_identity_shadow.
    let meta = k.memory_identity_shadow_meta(&a, 1, &KEY_V1).unwrap();
    assert_eq!(meta.phase, IndexPhase::Active);
    assert_eq!(meta.generation, saved_gen);
    assert_eq!(meta.verified_at_head, k.journal_head().unwrap().0);

    // R1-03: EVERY acknowledged write (4 seeded + 6 live) must survive with its exact KOID.
    for (ev, expected_koid) in &acked {
        let got = k
            .get(a.clone(), expected_koid)
            .unwrap_or_else(|e| panic!("acknowledged event {ev} ({expected_koid}) lost: {e:?}"));
        assert_eq!(got.koid, *expected_koid);
    }

    // R2-01: Replay an existing live batch BEFORE calling verify_memory_identity_shadow
    // so we prove recovered Active authority works directly without re-verification repair.
    let before_replay = k.memory_identity_metrics();
    let head_before_replay = k.journal_head().unwrap();
    let live_replay = k
        .append_memory_evidence(
            a.clone(),
            "live-b-5",
            vec![rec("s1", "live-5", "live payload 5", 1005)],
        )
        .unwrap();
    let after_replay = k.memory_identity_metrics();
    assert_eq!(live_replay.inserted, 1);
    assert_eq!(live_replay.deduplicated, 0);
    assert_eq!(k.journal_head().unwrap(), head_before_replay);
    assert!(
        after_replay.indexed_probes > before_replay.indexed_probes,
        "pre-verify live replay must probe the recovered Active index"
    );
    assert_eq!(
        after_replay.canonical_scans, before_replay.canonical_scans,
        "pre-verify live replay must perform zero canonical scans"
    );

    // Now verify full canonical-vs-indexed parity.
    let ver = k.verify_memory_identity_shadow(&a, 1, &KEY_V1).unwrap();
    assert!(
        ver.is_clean(),
        "Active index parity must hold after abrupt SIGKILL: {ver:?}"
    );
    assert!(ver.evidence.canonical_count >= acked.len() as u64);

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

            {
                let (k, _engine) = open_v2(path, true, 10_000);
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
                let (k_un, _engine) = open_v2(path, false, 20_000);
                let koid = lookup_event_koid(&k_un, &a, "s1", "r-4");
                k_un.forget(&a, &koid, ForgetMode::Erase, None, None)
                    .unwrap();
                assert!(k_un.has_pending_memory_erases().unwrap());
                koid
            };

            // Hold Storage V2 open with a partial recovery page (mup/ persisted on disk)
            // until the parent kills this process abruptly.
            let (k_cfg, engine) = open_v2(path, true, 30_000);
            let fwd_keys: Vec<Vec<u8>> = engine
                .scan(b"me/")
                .unwrap()
                .into_iter()
                .filter(|(_, v)| {
                    v.windows(target_koid.as_bytes().len())
                        .any(|w| w == target_koid.as_bytes())
                })
                .map(|(k, _)| k)
                .collect();
            assert!(
                !fwd_keys.is_empty(),
                "expected at least one me/ forward entry for target before recovery"
            );

            let p1 = k_cfg
                .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                    max_obligations: 1,
                    max_rows: 1,
                })
                .unwrap();
            assert!(p1.has_more);
            assert!(k_cfg.has_pending_memory_erases().unwrap());
            let cursor = engine
                .get(b"mup/")
                .unwrap()
                .expect("durable mup/ cursor must exist after partial recovery page");

            let mut out = std::io::stdout().lock();
            writeln!(out, "TARGET:{}", target_koid.to_hex()).unwrap();
            writeln!(out, "CURSOR:{}", encode_hex(&cursor)).unwrap();
            for fk in &fwd_keys {
                writeln!(out, "FWD:{}", encode_hex(fk)).unwrap();
            }
            writeln!(out, "CURSOR_READY").unwrap();
            out.flush().unwrap();

            std::thread::sleep(Duration::from_secs(60));
            return;
        }
    }

    let dir = TempDb::new("pending-recovery");
    let exe = std::env::current_exe().expect("current test exe");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "sigkill_with_pending_mu_and_mup_recovers_completely",
            "--nocapture",
        ])
        .env(ENV_DB_DIR, dir.path())
        .env(ENV_ROLE, "pending-recovery")
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn child");

    let rx = spawn_line_reader(child.stdout.take().expect("child stdout"));
    let lines = wait_for_marker(&rx, &mut child, "CURSOR_READY");

    // Abrupt OS termination while Storage V2 is open with durable mu/ + mup/ state (R1-04).
    kill_and_assert_abrupt(&mut child);

    let mut target_koid: Option<KOID> = None;
    let mut saved_cursor: Option<Vec<u8>> = None;
    let mut saved_fwd_keys: Vec<Vec<u8>> = Vec::new();
    for line in lines {
        if let Some(hex) = line.strip_prefix("TARGET:") {
            target_koid = Some(KOID::from_hex(hex).unwrap());
        } else if let Some(hex) = line.strip_prefix("CURSOR:") {
            saved_cursor = Some(decode_hex(hex));
        } else if let Some(hex) = line.strip_prefix("FWD:") {
            saved_fwd_keys.push(decode_hex(hex));
        }
    }
    let target_koid = target_koid.expect("child must report target KOID");
    let saved_cursor = saved_cursor.expect("child must report persisted mup/ cursor bytes");
    assert!(!saved_fwd_keys.is_empty());

    // Reopen from disk.
    let (k, engine) = open_v2(dir.path(), true, 40_000);
    let a = alice();

    // R1-01: Exact persisted mup/ cursor bytes MUST survive SIGKILL.
    assert!(k.has_pending_memory_erases().unwrap());
    assert!(matches!(
        k.get(a.clone(), &target_koid),
        Err(KError::NotFound(_))
    ));
    assert_eq!(
        engine.get(b"mup/").unwrap(),
        Some(saved_cursor.clone()),
        "persisted mup/ cursor bytes must survive abrupt SIGKILL unchanged"
    );

    let mut total_completed = 0usize;
    let mut pages = 0usize;
    let mut saw_cursor_advance = false;
    let decode_cursor_pos = |raw: &[u8]| -> (u8, Vec<u8>) {
        assert!(raw.len() >= 6, "mup/ cursor too short");
        assert_eq!(raw[0], 1, "unexpected mup/ cursor format version");
        let phase = raw[1];
        let key_len = u32::from_be_bytes(raw[2..6].try_into().unwrap()) as usize;
        assert!(raw.len() >= 6 + key_len, "mup/ cursor truncated key");
        (phase, raw[6..6 + key_len].to_vec())
    };
    let assert_physically_erased = |kk: &Kernel, eng: &AikoqlStorageEngineV2, label: &str| {
        assert!(
            !kk.has_pending_memory_erases().unwrap(),
            "{label}: mu/ must be cleared"
        );
        assert!(
            eng.get(b"mup/").unwrap().is_none(),
            "{label}: mup/ must be cleared"
        );
        assert!(
            matches!(kk.get(a.clone(), &target_koid), Err(KError::NotFound(_))),
            "{label}: erased target must return NotFound before rebuild"
        );
        let mr_rows = eng.scan(b"mr/").unwrap();
        assert!(
            mr_rows
                .iter()
                .all(|(key, _)| !key.ends_with(target_koid.as_bytes())),
            "{label}: no mr/ reverse entry for erased target may survive recovery"
        );
        assert_eq!(
            mr_rows.len(),
            8,
            "{label}: all 7 surviving evidence + 1 batch receipt reverse entries must remain intact before rebuild"
        );
        for fk in &saved_fwd_keys {
            assert!(
                eng.get(fk).unwrap().is_none(),
                "{label}: target me/ forward entry must be physically removed before rebuild"
            );
        }
    };

    let saved_pos = decode_cursor_pos(&saved_cursor);
    for _ in 0..100 {
        pages += 1;
        let report = k
            .reconcile_unconfigured_memory_erases(EraseRecoveryBudget {
                max_obligations: 1,
                max_rows: 1,
            })
            .unwrap();
        total_completed += report.completed;
        if pages == 1 && report.has_more {
            let next_cursor = engine
                .get(b"mup/")
                .unwrap()
                .expect("mup/ cursor must remain present while has_more is true");
            let next_pos = decode_cursor_pos(&next_cursor);
            assert!(
                next_pos > saved_pos,
                "first resumed recovery page must strictly advance (phase, last_key): saved={saved_pos:?}, next={next_pos:?}"
            );
            saw_cursor_advance = true;
        }
        if !report.has_more {
            break;
        }
    }
    assert_eq!(total_completed, 1);
    assert!(
        pages > 1,
        "expected multi-page resume from persisted mup/ cursor"
    );
    assert!(
        saw_cursor_advance,
        "expected cursor to advance on resumed page 1"
    );

    // R1-02: Verify physical removal of mu/, mup/, mr/, and me/ BEFORE rebuilding!
    assert_physically_erased(&k, &engine, "post-recovery");

    // R2-02: Final clean reopen -> repeat physical removal assertions BEFORE rebuilding.
    drop(k);
    drop(engine);
    let (reopened, reopened_engine) = open_v2(dir.path(), true, 50_000);
    assert_physically_erased(&reopened, &reopened_engine, "final-reopen");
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
