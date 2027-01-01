//! P3-M3 — engine-native snapshot/restore (§58–60, docs/IMPLEMENTATION-PLAN-PHASE3.md).
//!
//! The snapshot marker (bkp006 pins its bytes — python-computed FIRST, before
//! the Rust writer existed, per testing-plan rule 4):
//!
//! `AKSN | format_version u16 LE | generation u64 LE | file_count u32 LE |
//!  per file, sorted by name: name_len u32 LE | name | file_size u64 LE |
//!  sha256-8 of the file content | sha256-8 over everything before it`
//!
//! The marker is the commit point: `snapshot_to` copies the pinned generation
//! (CURRENT, MANIFEST-{gen}, its segments, the identity/replica/placement logs
//! and checkpoints ≤ gen, and the torn-safe WAL prefix), verifies every copied
//! byte, then publishes the marker last. A dir without a valid marker is an
//! incomplete snapshot and `restore_from` refuses it — the crash windows
//! (bkp003) can therefore never leave a partial snapshot visible.

mod common;

use aikoql_storage_v2::db::{Config, Db};
use aikoql_storage_v2::format::{checksum8, Current, FormatError};
use aikoql_storage_v2::snapshot::{
    marker_path, restore_from, SnapshotFile, SnapshotInfo, SnapshotMarker,
};
use aikoql_storage_v2::wal::Op;
use common::{dir, hex, report_write};
use std::collections::BTreeMap;
#[cfg(windows)]
use std::io::BufRead as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn walk(db: &Db) -> BTreeMap<Vec<u8>, Vec<u8>> {
    db.scan(b"").unwrap().into_iter().collect()
}

/// bkp001 — snapshot → restore into a fresh dir → the full key-value walk of
/// the restored db byte-equals the live db (the oracle). The snapshot dir is
/// never consumed: the same snapshot restores again into a second fresh dir.
#[test]
fn bkp001_snapshot_restore_roundtrip_oracle() {
    let d = dir("bkp001-live");
    let mut cfg = Config::new(d.clone());
    cfg.memtable_bytes = 1024; // force real flushes and log generations
    cfg.l0_compact_trigger = 0;
    let db = Db::open(cfg).unwrap();
    for i in 0..200u64 {
        let k = format!("key{i:04}").into_bytes();
        db.put(&k, format!("value-{i}-{}", i * 31).as_bytes())
            .unwrap();
        if i % 25 == 24 {
            db.flush().unwrap();
        }
    }
    // Deletes and updates across generations — tombstones must survive.
    for i in (0..200u64).step_by(7) {
        let k = format!("key{i:04}").into_bytes();
        if i % 14 == 0 {
            db.delete(&k).unwrap();
        } else {
            db.put(&k, b"updated").unwrap();
        }
    }
    db.flush().unwrap();
    db.compact().unwrap(); // L1 output + relocation records ride along
    db.put(b"tail", b"after-compact").unwrap();
    let live = walk(&db);

    let snap = dir("bkp001-snap");
    let info = db.snapshot_to(&snap).unwrap();
    let current = Current::read(&d.join("CURRENT")).unwrap();
    assert_eq!(
        info.generation, current.manifest_generation,
        "the snapshot pins the CURRENT generation"
    );
    assert!(
        marker_path(&snap, info.generation).exists(),
        "the marker is the commit point"
    );

    let target = dir("bkp001-target").join("db");
    let restored = restore_from(&snap, target.clone()).unwrap();
    assert_eq!(
        walk(&restored),
        live,
        "restored walk diverged from the live db"
    );

    let target2 = dir("bkp001-target2").join("db");
    let restored2 = restore_from(&snap, target2).unwrap();
    assert_eq!(
        walk(&restored2),
        live,
        "the snapshot restores a second time"
    );

    // A non-empty target is refused, not clobbered.
    drop(restored);
    std::fs::write(target.join("junk"), b"x").unwrap();
    assert!(
        restore_from(&snap, target).is_err(),
        "restore must refuse a non-empty target"
    );

    // The live db keeps serving after the snapshot.
    db.put(b"more", b"x").unwrap();
    assert_eq!(db.get(b"more").unwrap(), Some(b"x".to_vec()));
}

/// bkp002 — concurrent-writer stress: snapshots land while a writer thread is
/// mid-run; every restored snapshot must be an exact dense prefix of the
/// committed batches (keys k{000000..n}, values exact) — a consistent pinned
/// generation, never a mix of two.
#[test]
fn bkp002_concurrent_writer_snapshots_pin_consistent_generations() {
    let d = dir("bkp002-live");
    let mut cfg = Config::new(d.clone());
    cfg.memtable_bytes = 4096;
    cfg.l0_compact_trigger = 0;
    let db = Arc::new(Db::open(cfg).unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicU64::new(0));
    let writer = {
        let (db, stop, done) = (Arc::clone(&db), Arc::clone(&stop), Arc::clone(&done));
        std::thread::spawn(move || {
            let mut b = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let k = format!("k{b:06}").into_bytes();
                let v = format!("v{b:06}-{}", b * 2654435761).into_bytes();
                db.put(&k, &v).unwrap();
                b += 1;
                done.store(b, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1)); // keep the race window open
            }
        })
    };
    // The writer must demonstrably overlap the snapshots, else the dense-
    // prefix check degenerates into bkp001. The old timing-only guard
    // ("total > 8" at the end) starved on loaded CI runners — CI run
    // 35446653580 failed it on BOTH oses with the writer blocked behind
    // eight back-to-back snapshots. Force the interleave instead: wait for
    // one batch to land before the first snapshot, and after each snapshot
    // wait for the next — no lock is held while waiting, so a healthy
    // writer always progresses and a dead one fails loudly.
    fn wait_progress(done: &AtomicU64, floor: u64) {
        let start = Instant::now();
        while done.load(Ordering::Relaxed) <= floor {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "writer stopped making progress at batch {floor}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    wait_progress(&done, 0);
    let snaps: Vec<PathBuf> = (0..8)
        .map(|i| {
            let s = dir(&format!("bkp002-snap-{i}"));
            db.snapshot_to(&s).unwrap();
            wait_progress(&done, done.load(Ordering::Relaxed));
            s
        })
        .collect();
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    let total = done.load(Ordering::Relaxed);
    assert!(
        total > 8,
        "the writer must still be mid-run during the snapshots"
    );

    for (i, s) in snaps.iter().enumerate() {
        let target = dir(&format!("bkp002-target-{i}")).join("db");
        let restored = restore_from(s, target).unwrap();
        let rows = walk(&restored);
        let n = rows.len() as u64;
        assert!(n <= total, "restored {n} rows, writer reached {total}");
        for b in 0..n {
            let k = format!("k{b:06}").into_bytes();
            let want = format!("v{b:06}-{}", b * 2654435761).into_bytes();
            assert_eq!(
                rows.get(&k),
                Some(&want),
                "batch {b} diverged in the restore"
            );
        }
        // rows.len() == n and every 0..n key matches: an exact dense prefix.
    }
}

// --- bkp003 child-kill harness (the KSE-15 pattern, cf. compact_crash.rs) ---

const CHILD_ENV: &str = "AIKOQL_V2_KILL_CHILD";
const DIR_ENV: &str = "AIKOQL_V2_KILL_DIR";
const SNAP_ENV: &str = "AIKOQL_V2_KILL_SNAP_DIR";
const SNAP_PARK_ENV: &str = "AIKOQL_V2_SNAP_PARK";
const PLACE_PARK_ENV: &str = "AIKOQL_V2_PLACE_PARK";

fn child_dir() -> PathBuf {
    PathBuf::from(std::env::var(DIR_ENV).expect("child dir env"))
}

fn child_snap_dir() -> PathBuf {
    PathBuf::from(std::env::var(SNAP_ENV).expect("child snap dir env"))
}

fn spawn_child(test_name: &str, dir: &Path, snap: &Path, stage: &str) -> Child {
    Command::new(std::env::current_exe().expect("current exe"))
        .arg("--exact")
        .arg(test_name)
        .env(CHILD_ENV, "1")
        .env(DIR_ENV, dir)
        .env(SNAP_ENV, snap)
        .env(SNAP_PARK_ENV, stage)
        .env(PLACE_PARK_ENV, stage)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child")
}

fn wait_for(path: &Path, timeout: Duration) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < timeout,
            "marker {} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// xorshift64 — parent and child derive the same deterministic workload.
fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut s = seed;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    }
}

fn ops() -> Vec<(bool, Vec<u8>, Vec<u8>)> {
    let mut next = rng(7);
    (0..120)
        .map(|i| {
            let k = format!("k{:03}", next() % 40).into_bytes();
            match next() % 10 {
                0..=6 => (true, k, format!("v{i:03}").into_bytes()),
                _ => (false, k, Vec::new()),
            }
        })
        .collect()
}

fn expected() -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
    ops()
        .into_iter()
        .map(|(p, k, v)| (k, if p { Some(v) } else { None }))
        .collect()
}

/// The live db survives the kill at every window — same oracle as the
/// compaction crash matrix (all values, no phantoms, seq resumes at 121).
fn verify_live(d: &Path) {
    let db = Db::open(Config::new(d.to_path_buf())).unwrap();
    for (k, want) in expected() {
        assert_eq!(
            db.get(&k).unwrap(),
            want,
            "key {:?} diverged after the kill",
            String::from_utf8_lossy(&k)
        );
    }
    for probe in 0..30u64 {
        let k = format!("z{probe:03}").into_bytes();
        assert_eq!(db.get(&k).unwrap(), None, "phantom key {probe}");
    }
    assert_eq!(db.put(b"next", b"x").unwrap(), 121, "no acked write lost");
}

/// bkp003 — child-kill at each snapshot window. The four windows are the
/// protocol's stages: after the copy, after the verify, and the two marker
/// publication boundaries (write / fsync). In every window the marker has
/// not committed, so no partial snapshot is visible: `restore_from` refuses
/// the dir — and the live db is untouched.
#[test]
fn bkp003_snapshot_crash_windows_never_leave_partial_visible() {
    const STAGES: [&str; 4] = [
        "after_copy",
        "after_verify",
        "FAIL_AFTER_SNAPSHOT_WRITE",
        "FAIL_AFTER_SNAPSHOT_FSYNC",
    ];
    if std::env::var_os(CHILD_ENV).is_some() {
        // The child reopens the seeded db and snapshots until it parks —
        // the parent kills it at the env-named stage.
        let db = Db::open(Config::new(child_dir())).unwrap();
        db.snapshot_to(&child_snap_dir()).unwrap();
        unreachable!("the parent kills the parked child");
    }
    for (i, stage) in STAGES.iter().enumerate() {
        let d = dir(&format!("bkp003-live-{i}"));
        let mut cfg = Config::new(d.clone());
        cfg.memtable_bytes = 512;
        cfg.l0_compact_trigger = 0;
        let db = Db::open(cfg).unwrap();
        for (put, k, v) in ops() {
            if put {
                db.put(&k, &v).unwrap();
            } else {
                db.delete(&k).unwrap();
            }
        }
        db.flush().unwrap();
        drop(db); // the child needs the directory lock

        let snap = dir(&format!("bkp003-snap-{i}"));
        let mut child = spawn_child(
            "bkp003_snapshot_crash_windows_never_leave_partial_visible",
            &d,
            &snap,
            stage,
        );
        wait_for(&snap.join(stage), Duration::from_secs(60));
        child.kill().expect("kill child");
        child.wait().expect("wait child");

        verify_live(&d);
        let target = dir(&format!("bkp003-target-{i}")).join("db");
        assert!(
            restore_from(&snap, target.clone()).is_err(),
            "window {stage}: a killed snapshot must never be restorable"
        );
        assert!(
            !target.join("CURRENT").exists(),
            "window {stage}: restore must leave no partial state"
        );
    }
}

/// bkp004 — byte-flip in a copied file → restore fails closed (no partial
/// restore, no silent degradation). Covers a segment, the marker itself,
/// and CURRENT.
#[test]
fn bkp004_damaged_snapshot_fails_closed() {
    fn flip(dir: &Path, name: &str) {
        let p = dir.join(name);
        let mut b = std::fs::read(&p).unwrap();
        assert!(!b.is_empty(), "{name} is empty");
        let mid = b.len() / 2;
        b[mid] ^= 0x01;
        std::fs::write(&p, b).unwrap();
    }
    fn assert_fails_closed(snap: &Path, target: &Path, what: &str) {
        let err = match restore_from(snap, target.to_path_buf()) {
            Err(e) => e,
            Ok(_) => panic!("{what}: restore of a damaged snapshot must fail"),
        };
        assert!(
            matches!(err, FormatError::Corrupt(_)),
            "{what}: expected fail-closed Corrupt, got {err}"
        );
        assert!(
            !target.join("CURRENT").exists(),
            "{what}: restore must leave no partial state"
        );
    }

    let d = dir("bkp004-live");
    let db = Db::open(Config::new(d.clone())).unwrap();
    for i in 0..30u64 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();

    // (a) a copied segment
    let snap = dir("bkp004-snap-seg");
    db.snapshot_to(&snap).unwrap();
    let seg = std::fs::read_dir(&snap)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("SEGMENT-"))
        .expect("the snapshot carries a segment");
    flip(&snap, &seg);
    assert_fails_closed(
        &snap,
        &dir("bkp004-target-seg").join("db"),
        "flipped segment",
    );

    // (b) the marker
    let snap = dir("bkp004-snap-marker");
    db.snapshot_to(&snap).unwrap();
    let m = std::fs::read_dir(&snap)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("SNAPSHOT-"))
        .expect("the snapshot carries a marker");
    flip(&snap, &m);
    assert_fails_closed(
        &snap,
        &dir("bkp004-target-marker").join("db"),
        "flipped marker",
    );

    // (c) CURRENT
    let snap = dir("bkp004-snap-current");
    db.snapshot_to(&snap).unwrap();
    flip(&snap, "CURRENT");
    assert_fails_closed(
        &snap,
        &dir("bkp004-target-current").join("db"),
        "flipped CURRENT",
    );
}

// PR6-R2-001 — restore must validate the marker's STRUCTURAL contract
// ("the snapshot carries a complete, self-consistent generation") before
// materializing the target. The marker checksum is valid by construction in
// every case below — checksum8 is not tamper resistance (see
// docs/checksum-threat-model.md), so structural validation must not lean on
// it. A structurally incomplete file list must be rejected with no partial
// target state.
fn r2_001_seed(name: &str) -> (Db, PathBuf) {
    let d = dir(name);
    let db = Db::open(Config::new(d.clone())).unwrap();
    for i in 0..30u64 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();
    (db, d)
}

/// Read the real marker, mutate its file list, re-encode (a fresh valid
/// checksum), and write it back.
fn r2_001_retamper(snap: &Path, mutate: impl FnOnce(&mut SnapshotMarker)) {
    let name = std::fs::read_dir(snap)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("SNAPSHOT-"))
        .expect("the snapshot carries a marker");
    let path = snap.join(name);
    let mut marker = SnapshotMarker::read(&path).unwrap();
    mutate(&mut marker);
    std::fs::write(&path, marker.encode()).unwrap();
}

fn r2_001_assert_rejected(snap: &Path, target: &Path, what: &str) {
    assert!(
        restore_from(snap, target.to_path_buf()).is_err(),
        "{what}: restore of a structurally incomplete snapshot must fail"
    );
    assert!(
        !target.exists(),
        "{what}: restore must not materialize a destination"
    );
}

#[test]
fn restore_rejects_marker_missing_current() {
    let (db, _d) = r2_001_seed("r2-001-a-live");
    let snap = dir("r2-001-a-snap");
    db.snapshot_to(&snap).unwrap();
    r2_001_retamper(&snap, |m| m.files.retain(|f| f.name != "CURRENT"));
    r2_001_assert_rejected(
        &snap,
        &dir("r2-001-a-target").join("db"),
        "marker missing CURRENT",
    );
}

#[test]
fn restore_rejects_marker_missing_manifest() {
    let (db, _d) = r2_001_seed("r2-001-b-live");
    let snap = dir("r2-001-b-snap");
    db.snapshot_to(&snap).unwrap();
    r2_001_retamper(&snap, |m| {
        m.files.retain(|f| !f.name.starts_with("MANIFEST-"))
    });
    r2_001_assert_rejected(
        &snap,
        &dir("r2-001-b-target").join("db"),
        "marker missing manifest",
    );
}

#[test]
fn restore_rejects_marker_missing_wal() {
    let (db, _d) = r2_001_seed("r2-001-c-live");
    let snap = dir("r2-001-c-snap");
    db.snapshot_to(&snap).unwrap();
    r2_001_retamper(&snap, |m| m.files.retain(|f| f.name != "WAL-000001.log"));
    r2_001_assert_rejected(
        &snap,
        &dir("r2-001-c-target").join("db"),
        "marker missing WAL",
    );
}

#[test]
fn restore_rejects_duplicate_marker_file_names() {
    let (db, _d) = r2_001_seed("r2-001-d-live");
    let snap = dir("r2-001-d-snap");
    db.snapshot_to(&snap).unwrap();
    r2_001_retamper(&snap, |m| {
        let cur = m
            .files
            .iter()
            .find(|f| f.name == "CURRENT")
            .expect("CURRENT in the marker")
            .clone();
        m.files.push(cur);
    });
    r2_001_assert_rejected(
        &snap,
        &dir("r2-001-d-target").join("db"),
        "duplicate marker file names",
    );
}

#[test]
fn restore_rejects_marker_generation_without_matching_manifest() {
    let (db, _d) = r2_001_seed("r2-001-e-live");
    let snap = dir("r2-001-e-snap");
    db.snapshot_to(&snap).unwrap();
    // Claim generation G+1 while carrying generation-G files: rename the
    // marker FILE too, so only the file-list content (MANIFEST-G vs the
    // claimed G+1) can expose the lie.
    let name = std::fs::read_dir(&snap)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.starts_with("SNAPSHOT-"))
        .expect("the snapshot carries a marker");
    let gen: u64 = name.strip_prefix("SNAPSHOT-").unwrap().parse().unwrap();
    std::fs::rename(
        snap.join(&name),
        snap.join(format!("SNAPSHOT-{:06}", gen + 1)),
    )
    .unwrap();
    r2_001_retamper(&snap, |m| m.generation += 1);
    r2_001_assert_rejected(
        &snap,
        &dir("r2-001-e-target").join("db"),
        "marker generation without its manifest",
    );
}

#[test]
fn restore_rejects_marker_missing_referenced_segment() {
    let (db, _d) = r2_001_seed("r2-001-f-live");
    let snap = dir("r2-001-f-snap");
    db.snapshot_to(&snap).unwrap();
    r2_001_retamper(&snap, |m| {
        let before = m.files.len();
        m.files.retain(|f| !f.name.starts_with("SEGMENT-"));
        assert!(m.files.len() < before, "the snapshot carries a segment");
    });
    r2_001_assert_rejected(
        &snap,
        &dir("r2-001-f-target").join("db"),
        "marker missing referenced segment",
    );
}

/// bkp006 — the marker golden bytes. Computed in python BEFORE the Rust
/// writer existed (testing-plan rule 4), over a fixed synthetic manifest:
/// six files, deterministic zero-padded contents, sorted names. A change in
/// this hex is a format break — a visible diff.
#[test]
fn bkp006_marker_golden_bytes() {
    let files = [
        ("CHECKPOINT-000004.log", 240u64),
        ("CURRENT", 22),
        ("IDENTITY-000005.log", 128),
        ("MANIFEST-000007", 57),
        ("SEGMENT-000003.seg", 4096),
        ("WAL-000001.log", 512),
    ];
    let marker = SnapshotMarker {
        format_version: 1,
        generation: 7,
        files: files
            .iter()
            .map(|(name, size)| {
                let mut c = name.as_bytes().to_vec();
                c.resize(*size as usize, 0);
                SnapshotFile {
                    name: name.to_string(),
                    size: *size,
                    checksum: checksum8(&c),
                }
            })
            .collect(),
    };
    assert_eq!(
        hex(&marker.encode()),
        "414b534e010007000000000000000600000015000000434845434b504f494e542d3030303030342e6c6f67\
         f000000000000000cd740f746e89b9720700000043555252454e5416000000000000008880ea4fd6cc96d7\
         130000004944454e544954592d3030303030352e6c6f67800000000000000098cf5ee521ee4e690f000000\
         4d414e49464553542d30303030303739000000000000002b0c896458933c31120000005345474d454e542d\
         3030303030332e7365670010000000000000baa2c5609b8035250e00000057414c2d3030303030312e6c6f67\
         00020000000000004d4cfcd717d07cfa6453a46db9cced68",
        "snapshot marker golden bytes changed — format break"
    );
}

// PR6-R2-010 — the encoder's canonical representation (unique names,
// ascending order) is the decoder's accepted language: decode must reject
// duplicates and noncanonical order, not normalize them silently.
fn encode_unsorted(marker: &SnapshotMarker) -> Vec<u8> {
    // encode() sorts — this local encoder emits entries in the GIVEN order,
    // so a noncanonical byte stream is constructible for the RED.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"AKSN");
    bytes.extend_from_slice(&marker.format_version.to_le_bytes());
    bytes.extend_from_slice(&marker.generation.to_le_bytes());
    bytes.extend_from_slice(&(marker.files.len() as u32).to_le_bytes());
    for f in &marker.files {
        bytes.extend_from_slice(&(f.name.len() as u32).to_le_bytes());
        bytes.extend_from_slice(f.name.as_bytes());
        bytes.extend_from_slice(&f.size.to_le_bytes());
        bytes.extend_from_slice(&f.checksum);
    }
    bytes.extend_from_slice(&checksum8(&bytes));
    bytes
}

#[test]
fn marker_decode_rejects_duplicate_names() {
    let file = |name: &str| SnapshotFile {
        name: name.into(),
        size: 1,
        checksum: checksum8(name.as_bytes()),
    };
    let marker = SnapshotMarker {
        format_version: 1,
        generation: 1,
        files: vec![file("CURRENT"), file("WAL-000001.log"), file("CURRENT")],
    };
    assert!(
        matches!(
            SnapshotMarker::decode(&marker.encode()),
            Err(FormatError::Corrupt(_))
        ),
        "decode must reject duplicate file names"
    );
}

#[test]
fn marker_decode_rejects_noncanonical_order() {
    let file = |name: &str| SnapshotFile {
        name: name.into(),
        size: 1,
        checksum: checksum8(name.as_bytes()),
    };
    let marker = SnapshotMarker {
        format_version: 1,
        generation: 1,
        files: vec![file("WAL-000001.log"), file("CURRENT")],
    };
    assert!(
        matches!(
            SnapshotMarker::decode(&encode_unsorted(&marker)),
            Err(FormatError::Corrupt(_))
        ),
        "decode must reject noncanonical (non-ascending) file order"
    );
}

#[test]
fn bkp006_marker_round_trip_and_fail_closed() {
    let marker = SnapshotMarker {
        format_version: 1,
        generation: 3,
        files: vec![
            SnapshotFile {
                name: "CURRENT".into(),
                size: 22,
                checksum: checksum8(b"x"),
            },
            SnapshotFile {
                name: "WAL-000001.log".into(),
                size: 9,
                checksum: checksum8(b"y"),
            },
        ],
    };
    let decoded = SnapshotMarker::decode(&marker.encode()).unwrap();
    assert_eq!(decoded.generation, 3);
    assert_eq!(decoded.files.len(), 2);
    assert_eq!(decoded.files[0].name, "CURRENT");
    assert_eq!(decoded.files[1].name, "WAL-000001.log");

    // Checksum mismatch fails closed.
    let mut bytes = marker.encode();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x01;
    assert!(matches!(
        SnapshotMarker::decode(&bytes),
        Err(FormatError::Corrupt(_))
    ));

    // Truncation fails closed.
    let bytes = marker.encode();
    assert!(matches!(
        SnapshotMarker::decode(&bytes[..bytes.len() - 3]),
        Err(FormatError::Corrupt(_))
    ));

    // An unknown-but-clean version is Unsupported, never trusted.
    let mut newer = marker;
    newer.format_version = 3;
    assert!(matches!(
        SnapshotMarker::decode(&newer.encode()),
        Err(FormatError::Unsupported(_))
    ));
}

/// The 100K copy-time cell (P3M3_SNAP_CELL=1, report-only): the snapshot of a
/// 100K-key db must be O(disk) file copies — measured, never asserted — and
/// the restored db holds all 100K rows (the correctness sanity).
#[test]
fn p3m3_snapshot_copy_time_cell() {
    if std::env::var("P3M3_SNAP_CELL").as_deref() != Ok("1") {
        return;
    }
    let d = dir("p3m3-cell-live");
    let mut cfg = Config::new(d.clone());
    cfg.memtable_bytes = 1 << 20; // ~100 flushes → real segment bytes to copy
    cfg.l0_compact_trigger = 0;
    let db = Db::open(cfg).unwrap();
    let mut batch = Vec::with_capacity(64);
    for i in 0..100_000u64 {
        let k = format!("key{i:06}").into_bytes();
        let v = format!("value-{i}").into_bytes();
        batch.push(Op::Put(k, v));
        if batch.len() == 64 {
            db.write(&batch).unwrap();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        db.write(&batch).unwrap();
    }
    let snap = dir("p3m3-cell-snap");
    let t = Instant::now();
    let info = db.snapshot_to(&snap).unwrap();
    let copy_s = t.elapsed().as_secs_f64();

    let target = dir("p3m3-cell-target").join("db");
    let restored = restore_from(&snap, target).unwrap();
    assert_eq!(
        walk(&restored).len(),
        100_000,
        "the restored db holds all rows"
    );

    let report = "E:/dreams/Mnemosyne/artifacts/storage-engine-v2/snapshot-copy-time.md";
    let _ = SnapshotInfo {
        generation: info.generation,
        file_count: info.file_count,
        bytes_copied: info.bytes_copied,
        last_seq: info.last_seq,
    };
    let body = format!(
        "# Snapshot Copy Time — P3-M3 (100K cell)\n\n\
         Generated only when `P3M3_SNAP_CELL=1`. Report cells, never asserts.\n\n\
         - keys: 100000 · batches of 64 · memtable 1 MiB · l0 trigger off\n\
         - snapshot generation: {} · files: {} · bytes copied: {}\n\
         - copy wall: {copy_s:.3} s\n",
        info.generation, info.file_count, info.bytes_copied,
    );
    report_write(std::path::Path::new(report), body);
}

// ---------------------------------------------------------------------------
// PR6-R2-011 — restore verification must stream, never hold the largest
// snapshot file in memory (review P1). Env-gated (RESTORE_NIGHTLY=1) RSS
// cell, the mem001/cps003 precedent: a ~128 MiB segment snapshot restored
// under a peak-RSS budget that only the streamed verify meets — the
// pre-R2-011 `std::fs::read` verify peaks at baseline + file size.
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn self_peak_over(pid: u32, ms: u32) -> u64 {
    let script = format!(
        "while (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ Write-Output (Get-Process -Id {pid}).WorkingSet64; Start-Sleep -Milliseconds 100 }}"
    );
    let mut sampler = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = sampler.stdout.take().unwrap();
    let mut peak = 0u64;
    for line in std::io::BufReader::new(out)
        .lines()
        .map_while(Result::ok)
        .take(ms as usize / 100 + 1)
    {
        if let Ok(v) = line.trim().parse::<u64>() {
            peak = peak.max(v);
        }
    }
    // Self-sampling: PowerShell exits when THIS process exits, so waiting
    // here deadlocks (its pipe fills, it blocks, we wait forever). Kill it.
    let _ = sampler.kill();
    let _ = sampler.wait();
    peak
}

#[test]
fn r2_011_restore_peak_rss_is_file_size_independent() {
    // WorkingSet64 polling is Windows-only (the mem001 precedent): elsewhere
    // the test is empty.
    #[cfg(windows)]
    {
        if std::env::var_os("RESTORE_NIGHTLY").is_none() {
            return; // strict opt-in: writes a ~128 MiB segment
        }
        let d = dir("r2-011-live");
        let mut config = Config::new(d.clone());
        config.memtable_bytes = 160 * 1024 * 1024;
        config.block_target = 160 * 1024 * 1024;
        let db = Db::open(config).unwrap();
        db.put(b"mt/observed", b"posting").unwrap();
        // 8 × 16 MiB values → one ~128 MiB block after the flush.
        let blob = vec![0xA5u8; 16 * 1024 * 1024];
        for i in 0..8u64 {
            db.put(&format!("blob{i:02}").into_bytes(), &blob).unwrap();
        }
        db.flush().unwrap();
        let snap = dir("r2-011-snap");
        let info = db.snapshot_to(&snap).unwrap();
        let marker = SnapshotMarker::read(&marker_path(&snap, info.generation)).unwrap();
        assert_eq!(marker.format_version, 2);
        assert_eq!(
            marker
                .files
                .iter()
                .filter(|file| file.name.starts_with("SEGMENT-"))
                .count(),
            1
        );
        drop(db);
        let baseline = self_peak_over(std::process::id(), 2000);
        // Restore on a helper thread while this process samples its own
        // peak RSS: the budget rules out buffering the ~128 MiB block.
        let snap2 = snap.clone();
        let target_parent = dir("r2-011-targets");
        let target = target_parent.join("target");
        let handle = std::thread::spawn(move || restore_from(&snap2, target));
        let peak = self_peak_over(std::process::id(), 8000);
        let restored = handle.join().unwrap().unwrap();
        assert_eq!(
            restored.get(b"blob07").unwrap(),
            Some(vec![0xA5u8; 16 * 1024 * 1024]),
            "the large value survives the restore"
        );
        println!(
            "R2-011 report: snapshot {} files / {} bytes; baseline {baseline} B, \
             restore peak {peak} B",
            info.file_count, info.bytes_copied
        );
        assert!(
            peak < baseline + 32 * 1024 * 1024,
            "restore peak RSS must not scale with the largest snapshot file: \
             peak {peak} vs baseline {baseline} + 32 MiB budget"
        );
    }
}

#[test]
fn restore_publication_child() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    if restore_from(&child_snap_dir(), child_dir()).is_err() {
        std::process::exit(42);
    }
}

fn wal_only_snapshot(root: &Path) -> (PathBuf, SnapshotInfo) {
    let source = Db::open(Config::new(root.join("source"))).unwrap();
    source.put(b"ordinary", b"value").unwrap();
    source.put(b"mt/observed", b"posting").unwrap();
    let snapshot = root.join("snapshot");
    let info = source.snapshot_to(&snapshot).unwrap();
    assert_eq!(info.last_seq, 2);
    (snapshot, info)
}

fn restore_park_path(root: &Path, stage: &str) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let marker = root.join(stage);
        if marker.is_file() {
            return marker;
        }
        // Both the staged layout and the pre-fix direct-copy layout have a marker here.
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path().join(stage);
            if path.is_file() {
                return path;
            }
        }
        assert!(Instant::now() < deadline, "restore never reached WAL copy");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn interrupted_wal_only_restore_leaves_no_database_at_the_destination() {
    let root = dir("interrupted-restore");
    let (snapshot, info) = wal_only_snapshot(&root);
    let target = root.join("restored");
    let mut child = spawn_child(
        "restore_publication_child",
        &target,
        &snapshot,
        "before_restore_wal",
    );
    let marker = restore_park_path(&root, "before_restore_wal");
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(marker.parent().unwrap().join("CURRENT").exists());
    assert!(
        !target.exists(),
        "an incomplete restore created a database at the destination"
    );

    let db = restore_from(&snapshot, target.clone()).unwrap();
    assert_eq!(db.last_seq(), info.last_seq);
    assert_eq!(
        db.get(b"ordinary").unwrap().as_deref(),
        Some(b"value".as_slice())
    );
    assert_eq!(
        db.get(b"mt/observed").unwrap().as_deref(),
        Some(b"posting".as_slice())
    );
    assert_eq!(
        Current::read(&target.join("CURRENT"))
            .unwrap()
            .format_version,
        2
    );
}

#[test]
fn restore_refuses_to_replace_a_database_opened_during_the_copy() {
    let root = dir("competing-restore");
    let (snapshot, _) = wal_only_snapshot(&root);
    let target = root.join("restored");
    let mut child = spawn_child(
        "restore_publication_child",
        &target,
        &snapshot,
        "before_restore_wal",
    );
    let marker = restore_park_path(&root, "before_restore_wal");
    let contender = Db::open(Config::new(target.clone())).unwrap();
    contender.put(b"competitor", b"keep").unwrap();
    std::fs::remove_file(marker).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(42));
    drop(contender);
    let db = Db::open(Config::new(target)).unwrap();
    assert_eq!(
        db.get(b"competitor").unwrap().as_deref(),
        Some(b"keep".as_slice())
    );
    assert_eq!(db.get(b"ordinary").unwrap(), None);
}

#[test]
fn restore_reserves_the_destination_without_replacing_a_late_empty_directory() {
    let root = dir("restore-late-destination");
    let (snapshot, _) = wal_only_snapshot(&root);
    let target = root.join("restored");
    let mut child = spawn_child(
        "restore_publication_child",
        &target,
        &snapshot,
        "before_restore_publish",
    );
    let marker = restore_park_path(&root, "before_restore_publish");
    assert!(!target.exists());
    std::fs::create_dir(&target).unwrap();
    std::fs::remove_file(marker).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(42));
    assert!(std::fs::read_dir(&target).unwrap().next().is_none());
}

#[test]
fn restore_rejects_a_checksummed_wal_with_a_torn_tail() {
    let root = dir("restore-torn-wal");
    let (snapshot, info) = wal_only_snapshot(&root);
    let wal_name = aikoql_storage_v2::db::WAL_FILE;
    let wal_path = snapshot.join(wal_name);
    let mut wal = std::fs::read(&wal_path).unwrap();
    wal.extend_from_slice(b"AKWF");
    std::fs::write(&wal_path, &wal).unwrap();

    let marker_path = marker_path(&snapshot, info.generation);
    let mut marker = SnapshotMarker::read(&marker_path).unwrap();
    let entry = marker
        .files
        .iter_mut()
        .find(|f| f.name == wal_name)
        .unwrap();
    entry.size = wal.len() as u64;
    entry.checksum = checksum8(&wal);
    std::fs::write(&marker_path, marker.encode()).unwrap();

    let target = root.join("restored");
    assert!(matches!(
        restore_from(&snapshot, target.clone()),
        Err(FormatError::Corrupt(_))
    ));
    assert!(!target.exists());
}

#[test]
fn restore_rejects_a_damaged_segment_block_with_a_valid_snapshot_checksum() {
    for version in [1, 2] {
        let root = dir("restore-damaged-segment-block");
        let source = Db::open(Config::new(root.join("source"))).unwrap();
        let value = vec![0xa5; 128 * 1024];
        source.put(b"ordinary", &value).unwrap();
        if version == 2 {
            source.put(b"mt/observed", b"posting").unwrap();
        }
        source.flush().unwrap();

        let snapshot = root.join("snapshot");
        let info = source.snapshot_to(&snapshot).unwrap();
        let marker_path = marker_path(&snapshot, info.generation);
        let mut marker = SnapshotMarker::read(&marker_path).unwrap();
        assert_eq!(marker.format_version, version);
        let segment = marker
            .files
            .iter_mut()
            .find(|f| f.name.starts_with("SEGMENT-"))
            .unwrap();
        let segment_path = snapshot.join(&segment.name);
        let mut bytes = std::fs::read(&segment_path).unwrap();
        let offset = bytes.windows(16).position(|w| w == &value[..16]).unwrap();
        bytes[offset + value.len() - 1] ^= 1;
        segment.checksum = checksum8(&bytes);
        std::fs::write(segment_path, &bytes).unwrap();
        std::fs::write(marker_path, marker.encode()).unwrap();

        let target = root.join("restored");
        assert!(
            matches!(
                restore_from(&snapshot, target.clone()),
                Err(FormatError::Corrupt(_))
            ),
            "restore accepted damage in format v{version}"
        );
        assert!(!target.exists());
    }
}

#[test]
fn restore_refuses_an_existing_empty_destination() {
    let root = dir("restore-existing-empty-destination");
    let (snapshot, _) = wal_only_snapshot(&root);
    let target = root.join("restored");
    std::fs::create_dir(&target).unwrap();
    assert!(matches!(
        restore_from(&snapshot, target.clone()),
        Err(FormatError::Invalid(_))
    ));
    assert!(std::fs::read_dir(&target).unwrap().next().is_none());
}

#[test]
fn restore_reopen_refuses_missing_or_replaced_published_databases() {
    for change in [
        "moved",
        "empty",
        "another db",
        "advanced db",
        "changed WAL",
        "missing CURRENT",
        "missing WAL",
        "missing LOCK",
    ] {
        let root = dir("restore-reopen-identity");
        let (snapshot, _) = wal_only_snapshot(&root);
        let target = root.join("restored");
        let moved = root.join("moved");
        let mut child = spawn_child(
            "restore_publication_child",
            &target,
            &snapshot,
            "after_restore_publish",
        );
        let marker = restore_park_path(&root, "after_restore_publish");
        let mut removed = None;
        match change {
            "missing CURRENT" | "missing WAL" | "missing LOCK" => {
                let name = match change {
                    "missing CURRENT" => "CURRENT",
                    "missing WAL" => aikoql_storage_v2::db::WAL_FILE,
                    _ => "LOCK",
                };
                let path = target.join(name);
                std::fs::remove_file(&path).unwrap();
                removed = Some(path);
            }
            "changed WAL" => {
                let other = root.join("other");
                let db = Db::open(Config::new(other.clone())).unwrap();
                db.put(b"ordinary", b"WRONG").unwrap();
                db.put(b"mt/observed", b"posting").unwrap();
                drop(db);
                let name = aikoql_storage_v2::db::WAL_FILE;
                let path = target.join(name);
                let changed = std::fs::read(other.join(name)).unwrap();
                assert_eq!(
                    std::fs::metadata(&path).unwrap().len(),
                    changed.len() as u64
                );
                std::fs::write(path, changed).unwrap();
            }
            "advanced db" => {
                let db = Db::open(Config::new(target.clone())).unwrap();
                db.put(b"competitor", b"keep").unwrap();
            }
            _ => {
                std::fs::rename(&target, &moved).unwrap();
                if change == "empty" {
                    std::fs::create_dir(&target).unwrap();
                } else if change == "another db" {
                    let db = Db::open(Config::new(target.clone())).unwrap();
                    db.put(b"competitor", b"keep").unwrap();
                }
            }
        }
        std::fs::remove_file(marker).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(42), "{change}");
        match change {
            "moved" => assert!(!target.exists()),
            "empty" => assert!(std::fs::read_dir(&target).unwrap().next().is_none()),
            "changed WAL" => {
                let db = Db::open(Config::new(target)).unwrap();
                assert_eq!(
                    db.get(b"ordinary").unwrap().as_deref(),
                    Some(b"WRONG".as_slice())
                );
            }
            "another db" | "advanced db" => {
                let db = Db::open(Config::new(target)).unwrap();
                assert_eq!(
                    db.get(b"competitor").unwrap().as_deref(),
                    Some(b"keep".as_slice())
                );
                assert_eq!(
                    db.get(b"ordinary").unwrap().is_some(),
                    change == "advanced db"
                );
            }
            _ => assert!(!removed.unwrap().exists(), "{change} recreated a file"),
        }
        if moved.exists() {
            let db = Db::open(Config::new(moved)).unwrap();
            assert_eq!(
                db.get(b"ordinary").unwrap().as_deref(),
                Some(b"value".as_slice())
            );
        }
    }
}

#[test]
fn restore_rejects_missing_or_misnamed_snapshot_files_before_publication() {
    for case in [
        "missing WAL",
        "WAL is directory",
        "two markers",
        "misnamed marker",
        "orphan segment",
    ] {
        let root = dir("restore-invalid-source");
        let (snapshot, info) = wal_only_snapshot(&root);
        let marker = marker_path(&snapshot, info.generation);
        let other_marker = marker_path(&snapshot, info.generation + 1);
        let wal = snapshot.join(aikoql_storage_v2::db::WAL_FILE);
        let expected = match case {
            "missing WAL" => {
                std::fs::remove_file(wal).unwrap();
                "metadata"
            }
            "WAL is directory" => {
                std::fs::remove_file(&wal).unwrap();
                std::fs::create_dir(wal).unwrap();
                "type/size"
            }
            "two markers" => {
                std::fs::copy(marker, other_marker).unwrap();
                "ambiguous"
            }
            "orphan segment" => {
                let name = "SEGMENT-999999.seg";
                let bytes = b"unreferenced data";
                std::fs::write(snapshot.join(name), bytes).unwrap();
                let mut inventory = SnapshotMarker::read(&marker).unwrap();
                inventory.files.push(SnapshotFile {
                    name: name.into(),
                    size: bytes.len() as u64,
                    checksum: checksum8(bytes),
                });
                inventory.files.sort_by(|a, b| a.name.cmp(&b.name));
                std::fs::write(marker, inventory.encode()).unwrap();
                "unreferenced segment"
            }
            _ => {
                std::fs::rename(marker, other_marker).unwrap();
                "contents say"
            }
        };
        let target = root.join("restored");
        assert!(
            matches!(
                restore_from(&snapshot, target.clone()),
                Err(FormatError::Corrupt(message)) if message.contains(expected)
            ),
            "{case}"
        );
        assert!(!target.exists(), "{case}");
    }
}

#[test]
fn restore_reopen_rejects_an_unrelated_segment_with_matching_metadata() {
    let root = dir("restore-reopen-segment");
    let snapshot = root.join("snapshot");
    let other = root.join("other");
    let mut name = None;
    for (path, value) in [(root.join("source"), b"value"), (other.clone(), b"WRONG")] {
        let db = Db::open(Config::new(path)).unwrap();
        db.put(b"ordinary", value).unwrap();
        db.put(b"mt/observed", b"posting").unwrap();
        db.flush().unwrap();
        if name.is_none() {
            let info = db.snapshot_to(&snapshot).unwrap();
            let marker = SnapshotMarker::read(&marker_path(&snapshot, info.generation)).unwrap();
            name = Some(
                marker
                    .files
                    .into_iter()
                    .find(|f| f.name.starts_with("SEGMENT-"))
                    .unwrap()
                    .name,
            );
        }
    }

    let target = root.join("restored");
    let mut child = spawn_child(
        "restore_publication_child",
        &target,
        &snapshot,
        "after_restore_publish",
    );
    let marker = restore_park_path(&root, "after_restore_publish");
    let name = name.unwrap();
    let path = target.join(&name);
    let unrelated = std::fs::read(other.join(&name)).unwrap();
    let published = std::fs::read(&path).unwrap();
    assert_eq!(unrelated.len(), published.len());
    assert_ne!(unrelated, published);
    std::fs::write(&path, &unrelated).unwrap();
    std::fs::remove_file(marker).unwrap();

    assert_eq!(child.wait().unwrap().code(), Some(42));
    assert_eq!(std::fs::read(path).unwrap(), unrelated);
}

#[test]
fn restore_checks_wal_path_identity_after_verification() {
    const STAGE: &str = "after_restore_wal_verify";
    if std::env::var_os(CHILD_ENV).is_some() {
        match restore_from(&child_snap_dir(), child_dir()) {
            Ok(db) => assert_eq!(db.put(b"after-restore", b"durable").unwrap(), 3),
            Err(FormatError::Invalid(reason)) if reason == "published restore WAL path changed" => {
                std::process::exit(42);
            }
            Err(err) => panic!("restore failed unexpectedly: {err}"),
        }
        return;
    }

    for replace in [false, true] {
        let root = dir("restore-wal-path-identity");
        let (snapshot, _) = wal_only_snapshot(&root);
        let target = root.join("restored");
        let mut child = spawn_child(
            "restore_checks_wal_path_identity_after_verification",
            &target,
            &snapshot,
            STAGE,
        );
        let marker = restore_park_path(&root, STAGE);
        let wal = target.join(aikoql_storage_v2::db::WAL_FILE);
        let original = root.join("original-wal");
        let bytes = std::fs::read(&wal).unwrap();
        if replace {
            std::fs::rename(&wal, &original).unwrap();
            std::fs::copy(&original, &wal).unwrap();
        }
        std::fs::remove_file(marker).unwrap();

        let status = child.wait().unwrap();
        if replace {
            assert_eq!(
                status.code(),
                Some(42),
                "restore accepted a detached WAL handle"
            );
            assert_eq!(std::fs::read(original).unwrap(), bytes);
            assert_eq!(std::fs::read(&wal).unwrap(), bytes);
        } else {
            assert!(status.success());
            let db = Db::open(Config::new(target)).unwrap();
            assert_eq!(db.last_seq(), 3);
            assert_eq!(
                db.get(b"after-restore").unwrap().as_deref(),
                Some(b"durable".as_slice())
            );
        }
    }
}
