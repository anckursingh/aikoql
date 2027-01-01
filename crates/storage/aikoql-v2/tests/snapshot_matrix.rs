//! PR6-007 — the snapshot composed failure-injection matrix (review §9).
//! Eight rows: four interleaves (write/flush/checkpoint/compaction issued
//! while the snapshot is mid-copy — the M33 redesign: the bulk copy holds
//! no locks, so the ops land CONCURRENTLY with it, and the snapshot's pin
//! keeps the captured set intact) and four crash/corruption windows (crash
//! mid-copy, crash after the marker commit, torn WAL tail, corrupt copied
//! file).
//!
//! One mechanism serves both kinds of row: AIKOQL_V2_SNAP_PARK "during_copy"
//! parks the copy loop after the first file, "after_marker" parks after the
//! marker publication. A kill-based row kills the parked child; an interleave
//! row releases the park by deleting the marker file.

mod common;

use aikoql_storage_v2::db::{Config, Db};
use aikoql_storage_v2::format::{Current, FormatError};
use aikoql_storage_v2::snapshot::{marker_path, restore_from, SnapshotInfo};
use common::dir;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PARK_ENV: &str = "AIKOQL_V2_SNAP_PARK";
const CHILD_ENV: &str = "SFM_CHILD";
const DIR_ENV: &str = "SFM_DIR";
const SNAP_ENV: &str = "SFM_SNAP_DIR";

fn walk(db: &Db) -> BTreeMap<Vec<u8>, Vec<u8>> {
    db.scan(b"").unwrap().into_iter().collect()
}

fn wait_for(path: &Path, timeout: Duration) {
    let start = std::time::Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < timeout,
            "marker {} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn segs_in(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("SEGMENT-"))
        .collect();
    v.sort();
    v
}

/// n puts + a flush: several segments exist, the walk is the oracle.
fn seed(d: &Path, n: u64) -> (Db, BTreeMap<Vec<u8>, Vec<u8>>) {
    let mut cfg = Config::new(d.to_path_buf());
    cfg.memtable_bytes = 512;
    cfg.l0_compact_trigger = 0;
    let db = Db::open(cfg).unwrap();
    for i in 0..n {
        db.put(format!("k{i:03}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();
    let oracle = walk(&db);
    (db, oracle)
}

// ---------------------------------------------------------------------------
// rows 1–4 — the interleaves
// ---------------------------------------------------------------------------

/// The interleave rows arm AIKOQL_V2_SNAP_PARK in THIS process (env is
/// process-wide and the harness runs tests in parallel). EVERY row holds
/// this lock: rows 1–4 while their arm is live, rows 5–8 so a snapshot of
/// theirs can never run inside a sibling's armed window and park by
/// accident (the exact hang sfm007 caught). Cheap — the matrix is small.
static PARK_LOCK: Mutex<()> = Mutex::new(());

struct ParkArm;

impl ParkArm {
    fn new(stage: &'static str) -> Self {
        std::env::set_var(PARK_ENV, stage);
        ParkArm
    }
}

impl Drop for ParkArm {
    fn drop(&mut self) {
        std::env::remove_var(PARK_ENV);
    }
}

/// Park the snapshot mid-copy in one thread, run `op` in another (M33: it
/// runs CONCURRENTLY with the lock-free bulk copy — the pin protects the
/// captured set), release the park, join both. Deterministic, no timing
/// window.
fn interleave(db: &Arc<Db>, snap: &Path, op: impl FnOnce() + Send + 'static) -> SnapshotInfo {
    let _serial = PARK_LOCK.lock().unwrap();
    let _arm = ParkArm::new("during_copy");
    let snap_t = {
        let (db, snap) = (Arc::clone(db), snap.to_path_buf());
        std::thread::spawn(move || db.snapshot_to(&snap))
    };
    wait_for(&snap.join("during_copy"), Duration::from_secs(30));
    let op_t = std::thread::spawn(op);
    std::fs::remove_file(snap.join("during_copy")).expect("release the park");
    let info = snap_t.join().expect("snapshot thread").expect("snapshot");
    op_t.join().expect("op thread");
    info
}

/// Row 4's interleave: `op` runs to COMPLETION under the armed pin — the
/// park releases only after the op joins, so a compact's deletion phase
/// always runs while the snapshot's guard is armed. The shared
/// `interleave` releases first: a fast snapshot then disarms the pin
/// before a slow compact deletes (both orderings are correct product
/// behavior — the copies are done before disarm — but the count
/// assertion becomes a timing window; the archived `sfm004-pin-window-
/// flake` RED is that window firing). The park releases before the op
/// panic propagates, so the snapshot thread can never leak parked.
fn interleave_op_under_pin(
    db: &Arc<Db>,
    snap: &Path,
    op: impl FnOnce() + Send + 'static,
) -> SnapshotInfo {
    let _serial = PARK_LOCK.lock().unwrap();
    let _arm = ParkArm::new("during_copy");
    let snap_t = {
        let (db, snap) = (Arc::clone(db), snap.to_path_buf());
        std::thread::spawn(move || db.snapshot_to(&snap))
    };
    wait_for(&snap.join("during_copy"), Duration::from_secs(30));
    let op_t = std::thread::spawn(op);
    let op_result = op_t.join();
    std::fs::remove_file(snap.join("during_copy")).expect("release the park");
    op_result.expect("op thread");
    snap_t.join().expect("snapshot thread").expect("snapshot")
}

/// row 1 — write during snapshot → the snapshot stays at the pinned
/// generation: the write lands concurrently with the lock-free copy, and
/// is invisible to the snapshot (its WAL frame is beyond the captured
/// prefix).
#[test]
fn sfm001_write_during_snapshot_stays_at_pinned_generation() {
    let d = dir("sfm001-live");
    let (db, before) = seed(&d, 40);
    let db = Arc::new(db);
    let g0 = Current::read(&d.join("CURRENT"))
        .unwrap()
        .manifest_generation;

    let snap = dir("sfm001-snap");
    let info = interleave(&db, &snap, {
        let db = Arc::clone(&db);
        move || {
            db.put(b"late", b"x").unwrap();
        }
    });

    assert_eq!(
        info.generation, g0,
        "the snapshot pins the pre-write generation"
    );
    assert!(
        marker_path(&snap, g0).exists(),
        "the marker is the commit point"
    );
    let restored = restore_from(&snap, dir("sfm001-target").join("db")).unwrap();
    assert_eq!(
        walk(&restored),
        before,
        "the write is invisible to the snapshot"
    );
    assert_eq!(
        db.get(b"late").unwrap(),
        Some(b"x".to_vec()),
        "the write is visible live"
    );
}

/// row 2 — flush during snapshot → the pinned generation remains complete:
/// the concurrent put+flush lands while the copy is in flight (its
/// segment publication and WAL truncate can't touch the pinned set or the
/// already-captured WAL prefix), which restores byte-exact at the
/// pre-flush state.
#[test]
fn sfm002_flush_during_snapshot_pins_complete_generation() {
    let d = dir("sfm002-live");
    let (db, _) = seed(&d, 40);
    let db = Arc::new(db);
    for i in 40..48 {
        db.put(format!("k{i:03}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    let g0 = Current::read(&d.join("CURRENT"))
        .unwrap()
        .manifest_generation;
    let before = walk(&db);

    let snap = dir("sfm002-snap");
    let info = interleave(&db, &snap, {
        let db = Arc::clone(&db);
        move || {
            db.put(b"late", b"x").unwrap();
            db.flush().unwrap();
        }
    });

    assert_eq!(
        info.generation, g0,
        "the snapshot pins the pre-flush generation"
    );
    let restored = restore_from(&snap, dir("sfm002-target").join("db")).unwrap();
    assert_eq!(
        walk(&restored),
        before,
        "the pinned generation restores complete"
    );
    assert_eq!(db.get(b"late").unwrap(), Some(b"x".to_vec()));
    assert!(
        Current::read(&d.join("CURRENT"))
            .unwrap()
            .manifest_generation
            > g0,
        "the flush landed and bumped the generation"
    );
}

/// A generation carried in a snapshot file name (MANIFEST-{g},
/// CHECKPOINT-{g}.log, IDENTITY/REPLICA/PLACEMENT-{g}.log, SNAPSHOT-{g}).
/// Segment ids are NOT generations and never parse here — their names don't
/// end in six digits.
fn snap_gen(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".log").unwrap_or(name);
    let digits = stem.rsplit_once('-')?.1;
    (digits.len() == 6 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

/// row 3 — write+flush during snapshot → no mixed generations: the snapshot
/// carries only files of its pinned generation (the write+flush land
/// concurrently with the lock-free copy, but the snapshot's set was fixed
/// at capture). (The name says "checkpoint"; the actual
/// checkpoint-during-snapshot interleave is the row-3b test right below —
/// kept separate per the Round-2 review.)
#[test]
fn sfm003_checkpoint_during_snapshot_no_mixed_generations() {
    let d = dir("sfm003-live");
    let (db, _) = seed(&d, 40);
    let db = Arc::new(db);
    for i in 40..48 {
        db.put(format!("k{i:03}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    let g0 = Current::read(&d.join("CURRENT"))
        .unwrap()
        .manifest_generation;
    let before = walk(&db);

    let snap = dir("sfm003-snap");
    let info = interleave(&db, &snap, {
        let db = Arc::clone(&db);
        move || {
            db.put(b"late", b"x").unwrap();
            db.flush().unwrap();
        }
    });

    assert_eq!(info.generation, g0);
    for e in std::fs::read_dir(&snap).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(gen) = snap_gen(&name) {
            assert!(
                gen <= g0,
                "mixed generation: {name} carries {gen} > pinned {g0}"
            );
        }
    }
    let restored = restore_from(&snap, dir("sfm003-target").join("db")).unwrap();
    assert_eq!(walk(&restored), before);
    assert!(
        Current::read(&d.join("CURRENT"))
            .unwrap()
            .manifest_generation
            > g0
    );
}

/// row 3b — CHECKPOINT during snapshot (PR6-R2-004): a real
/// `checkpoint_now()` — publish CHECKPOINT-{g}, prune older deltas — lands
/// while the lock-free copy is in flight, and its prune must skip the
/// pinned set. The dangerous interaction the original review named
/// (checkpoint prunes while the snapshot still needs ≤g files) is
/// structurally impossible: pinned here, not assumed.
#[test]
fn sfm003_checkpoint_during_snapshot_preserves_pinned_generation() {
    let d = dir("sfm003b-live");
    let (db, _) = seed(&d, 40);
    let db = Arc::new(db);
    for i in 40..48 {
        db.put(format!("k{i:03}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    let g0 = Current::read(&d.join("CURRENT"))
        .unwrap()
        .manifest_generation;
    let before = walk(&db);
    let ckps_in = |p: &Path| -> usize {
        std::fs::read_dir(p)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("CHECKPOINT-"))
            .count()
    };
    assert_eq!(ckps_in(&d), 0, "no checkpoint has been published yet");

    let snap = dir("sfm003b-snap");
    let info = interleave(&db, &snap, {
        let db = Arc::clone(&db);
        move || {
            db.checkpoint_now().unwrap();
        }
    });

    assert_eq!(
        info.generation, g0,
        "the snapshot pins the pre-checkpoint generation"
    );
    for e in std::fs::read_dir(&snap).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(gen) = snap_gen(&name) {
            assert!(
                gen <= g0,
                "mixed generation: {name} carries {gen} > pinned {g0}"
            );
        }
    }
    let restored = restore_from(&snap, dir("sfm003b-target").join("db")).unwrap();
    assert_eq!(
        walk(&restored),
        before,
        "the pinned generation restores exact at the pre-checkpoint state"
    );
    assert!(
        ckps_in(&d) > 0,
        "the checkpoint landed (published) during the copy"
    );
    assert_eq!(walk(&db), before, "the checkpoint changed no state");
}

/// row 4 — compaction during snapshot → the referenced segments remain
/// available: the interleaved compact merges and swaps the live segments
/// while the snapshot's copy is parked mid-flight, but the deletion skips
/// the pinned names — they survive on disk as leftovers (the tolerated
/// class) and the copies restore byte-exact. The op runs to completion
/// under the armed pin (interleave_op_under_pin), so the deletion always
/// meets the pin — no timing window on the count.
#[test]
fn sfm004_compaction_during_snapshot_referenced_segments_remain_available() {
    let d = dir("sfm004-live");
    let (db, before) = seed(&d, 200);
    let db = Arc::new(db);
    let live_segs_before = segs_in(&d).len();
    assert!(
        live_segs_before > 1,
        "the baseline must span several segments"
    );

    let snap = dir("sfm004-snap");
    let _info = interleave_op_under_pin(&db, &snap, {
        let db = Arc::clone(&db);
        move || {
            db.compact().unwrap();
        }
    });

    assert!(
        segs_in(&d).len() >= live_segs_before,
        "the interleaved compaction skipped the pinned segments — none of \
         the captured set was deleted"
    );
    let restored = restore_from(&snap, dir("sfm004-target").join("db")).unwrap();
    assert_eq!(
        walk(&restored),
        before,
        "referenced segments remain available"
    );
    assert_eq!(walk(&db), before, "the live db converged to the same state");
}

// ---------------------------------------------------------------------------
// rows 5–6 — the kill-based crash windows (child process, bkp003 pattern)
// ---------------------------------------------------------------------------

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
        .env(PARK_ENV, stage)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child")
}

/// row 5 — crash during file copy → no valid snapshot marker: the marker is
/// published last, so a mid-copy kill leaves an unmarked (unrestorable) dir
/// and the live db untouched.
#[test]
fn sfm005_crash_during_copy_leaves_no_valid_marker() {
    if std::env::var_os(CHILD_ENV).is_some() {
        let db = Db::open(Config::new(child_dir())).unwrap();
        db.snapshot_to(&child_snap_dir()).unwrap();
        unreachable!("the parent kills the parked child");
    }
    let _serial = PARK_LOCK.lock().unwrap();
    let d = dir("sfm005-live");
    let (db, expected) = seed(&d, 40);
    drop(db); // the child needs the directory lock

    let snap = dir("sfm005-snap");
    let mut child = spawn_child(
        "sfm005_crash_during_copy_leaves_no_valid_marker",
        &d,
        &snap,
        "during_copy",
    );
    wait_for(&snap.join("during_copy"), Duration::from_secs(30));
    child.kill().expect("kill child");
    child.wait().expect("wait child");

    assert!(snap.join("CURRENT").exists(), "the kill landed mid-copy");
    let markers: Vec<String> = std::fs::read_dir(&snap)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("SNAPSHOT-"))
        .collect();
    assert!(
        markers.is_empty(),
        "a mid-copy kill must leave no valid marker"
    );
    let target = dir("sfm005-target").join("db");
    assert!(
        restore_from(&snap, target.clone()).is_err(),
        "an unmarked dir is never restorable"
    );
    assert!(!target.join("CURRENT").exists(), "no partial restore");

    let live = Db::open(Config::new(d)).unwrap();
    assert_eq!(walk(&live), expected, "the live db is untouched");
}

/// row 6 — crash after marker → restore succeeds: the marker is the commit
/// point; a kill after it leaves a fully restorable snapshot.
#[test]
fn sfm006_crash_after_marker_restores() {
    if std::env::var_os(CHILD_ENV).is_some() {
        let db = Db::open(Config::new(child_dir())).unwrap();
        db.snapshot_to(&child_snap_dir()).unwrap();
        unreachable!("the parent kills the parked child");
    }
    let _serial = PARK_LOCK.lock().unwrap();
    let d = dir("sfm006-live");
    let (db, expected) = seed(&d, 40);
    drop(db);

    let snap = dir("sfm006-snap");
    let mut child = spawn_child(
        "sfm006_crash_after_marker_restores",
        &d,
        &snap,
        "after_marker",
    );
    wait_for(&snap.join("after_marker"), Duration::from_secs(30));
    child.kill().expect("kill child");
    child.wait().expect("wait child");

    let restored = restore_from(&snap, dir("sfm006-target").join("db")).unwrap();
    assert_eq!(
        walk(&restored),
        expected,
        "a committed marker survives the crash"
    );

    let live = Db::open(Config::new(d)).unwrap();
    assert_eq!(walk(&live), expected, "the live db is untouched");
}

// ---------------------------------------------------------------------------
// rows 7–8 — deterministic corruption windows (no crash harness needed)
// ---------------------------------------------------------------------------

/// row 7 — torn WAL tail → acknowledged state preserved: garbage appended
/// past the acked frames (the exact bytes a crash mid-append leaves) never
/// rides into the snapshot — only the torn-safe prefix is copied.
#[test]
fn sfm007_torn_wal_tail_preserves_acknowledged_state() {
    let _serial = PARK_LOCK.lock().unwrap();
    let d = dir("sfm007-live");
    let (db, expected) = seed(&d, 40);
    let wal = std::fs::read_dir(&d)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("WAL-"))
        .expect("the WAL file");
    // The flush in seed() drained the committer, so nothing can append
    // between this garbage and the snapshot's locked WAL read.
    let mut f = std::fs::OpenOptions::new().append(true).open(&wal).unwrap();
    std::io::Write::write_all(&mut f, &[0xAB; 16]).unwrap();
    drop(f);

    let snap = dir("sfm007-snap");
    db.snapshot_to(&snap).unwrap();
    let restored = restore_from(&snap, dir("sfm007-target").join("db")).unwrap();
    assert_eq!(walk(&restored), expected, "the torn tail never rides along");
    let snap_wal = std::fs::metadata(snap.join(wal.file_name().unwrap()))
        .unwrap()
        .len();
    let live_wal = std::fs::metadata(&wal).unwrap().len();
    assert!(
        snap_wal < live_wal,
        "the snapshot carries only the torn-safe prefix ({snap_wal} of {live_wal} B)"
    );
}

/// row 8 — corrupt copied file → restore fails closed (the matrix's own
/// re-pin of the bkp004 property through the matrix machinery).
#[test]
fn sfm008_corrupt_copied_file_restore_fails_closed() {
    let _serial = PARK_LOCK.lock().unwrap();
    let d = dir("sfm008-live");
    let db = Db::open(Config::new(d)).unwrap();
    for i in 0..30u64 {
        db.put(format!("k{i:03}").as_bytes(), b"v").unwrap();
    }
    db.flush().unwrap();

    let snap = dir("sfm008-snap");
    db.snapshot_to(&snap).unwrap();
    let seg = segs_in(&snap)
        .into_iter()
        .next()
        .expect("a segment was copied");
    let p = snap.join(seg);
    let mut b = std::fs::read(&p).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0x01;
    std::fs::write(&p, b).unwrap();

    let target = dir("sfm008-target").join("db");
    assert!(
        matches!(
            restore_from(&snap, target.clone()),
            Err(FormatError::Corrupt(_))
        ),
        "a corrupted copied file must fail closed"
    );
    assert!(!target.join("CURRENT").exists(), "no partial restore");
}

/// row 9 — large WAL snapshot has bounded RSS (PR6-R3-003): snapshot
/// creation must not materialize the WAL. memtable_bytes is huge, so ~96 MiB
/// of WAL stays unflushed; a sampler thread records peak process RSS across
/// snapshot_to and the growth must stay under a fixed limit. The restore
/// afterwards proves the bounded copy lost nothing.
#[test]
fn sfm009_large_wal_snapshot_has_bounded_rss() {
    let _serial = PARK_LOCK.lock().unwrap();
    let d = dir("sfm009-live");
    let mut cfg = Config::new(d.clone());
    cfg.memtable_bytes = 1 << 30; // 1 GiB: nothing auto-flushes the 96 MiB
    cfg.checkpoint_bytes = 0;
    cfg.compact_background = false;
    let db = Db::open(cfg).unwrap();
    let val = vec![b'v'; 4 << 20]; // 24 × 4 MiB = 96 MiB of unflushed WAL
    for i in 0..24u64 {
        db.put(format!("k{i:03}").as_bytes(), &val).unwrap();
    }
    let expected = walk(&db);

    // Baseline after the writes, before any snapshot work. The sampler runs
    // on a helper thread — sampling own RSS inline deadlocks (the P4-M6
    // pipe trap), the helper never allocates into a channel either.
    let base = common::self_rss_kb();
    assert!(base > 0, "the RSS sampler returned 0 on this platform");
    let peak = Arc::new(AtomicU64::new(base));
    let stop = Arc::new(AtomicBool::new(false));
    let (p2, s2) = (Arc::clone(&peak), Arc::clone(&stop));
    let sampler = std::thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            p2.fetch_max(common::self_rss_kb(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(10));
        }
    });

    let snap = dir("sfm009-snap");
    db.snapshot_to(&snap).unwrap();
    stop.store(true, Ordering::Relaxed);
    sampler.join().expect("sampler thread");

    let growth_kb = peak.load(Ordering::Relaxed).saturating_sub(base);
    assert!(
        growth_kb < 48 << 10,
        "snapshot copied the WAL into memory: RSS grew {growth_kb} KiB \
         (peak {} KiB over base {base} KiB) — the streamed copy must stay \
         far below the 48 MiB limit",
        peak.load(Ordering::Relaxed)
    );

    let restored = restore_from(&snap, dir("sfm009-target").join("db")).unwrap();
    assert_eq!(walk(&restored), expected, "the bounded copy lost nothing");
}
