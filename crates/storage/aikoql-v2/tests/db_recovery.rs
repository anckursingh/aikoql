//! SE2-M3 — bounded recovery (TESTING-PLAN-V2 row V2-M3): open reads only
//! the manifest + active WAL (historical segment data untouched), missing
//! segment fails closed, orphan segments are reported not fatal, and the
//! KSE-082B classifier holds at the Db boundary.

mod common;

use aikoql_storage_v2::db::{manifest_path, orphan_segments, segment_path, Config, Db, WAL_FILE};
use aikoql_storage_v2::format::{Current, FormatError, Manifest};
use aikoql_storage_v2::wal::{encode_frame, Op};
use common::dir;
use std::io::Write;

#[test]
fn reopen_touches_only_manifest_and_active_wal() {
    let d = dir("rec-touch");
    let db = Db::open(Config::new(d.clone())).unwrap();
    db.put(b"k1", b"v1").unwrap();
    db.put(b"k2", b"v2").unwrap();
    db.put(b"k3", b"v3").unwrap();
    db.flush().unwrap();
    db.put(b"k4", b"v4").unwrap();
    drop(db);

    // crash mid-append: garbage behind the last complete frame
    let mut wal = std::fs::OpenOptions::new()
        .append(true)
        .open(d.join(WAL_FILE))
        .unwrap();
    wal.write_all(&[0xde, 0xad, 0xbe]).unwrap();
    drop(wal);
    let seg_before = std::fs::read(segment_path(&d, 1)).unwrap();
    let manifest_before = std::fs::read(manifest_path(&d, 2)).unwrap();

    let db = Db::open(Config::new(d.clone())).unwrap();
    assert_eq!(db.get(b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(db.get(b"k4").unwrap(), Some(b"v4".to_vec()));
    assert_eq!(
        std::fs::read(segment_path(&d, 1)).unwrap(),
        seg_before,
        "historical segment bytes must be untouched by reopen"
    );
    assert_eq!(
        std::fs::read(manifest_path(&d, 2)).unwrap(),
        manifest_before,
        "the manifest must be read, never rewritten, by reopen"
    );
    // the torn tail was truncated: the WAL holds exactly the one unflushed frame
    let frame = encode_frame(4, &[Op::Put(b"k4".to_vec(), b"v4".to_vec())]).unwrap();
    assert_eq!(
        std::fs::metadata(d.join(WAL_FILE)).unwrap().len() as usize,
        frame.len()
    );
}

#[test]
fn reopen_replays_only_the_active_wal() {
    let d = dir("rec-active");
    let db = Db::open(Config::new(d.clone())).unwrap();
    for i in 1..=3u64 {
        db.put(format!("k{i}").as_bytes(), format!("v{i}").as_bytes())
            .unwrap();
    }
    db.flush().unwrap();
    assert_eq!(std::fs::metadata(d.join(WAL_FILE)).unwrap().len(), 0);
    db.put(b"k4", b"v4").unwrap();
    // the WAL holds ONLY the unflushed batch — flushed data is not replayed
    let frame = encode_frame(4, &[Op::Put(b"k4".to_vec(), b"v4".to_vec())]).unwrap();
    assert_eq!(
        std::fs::metadata(d.join(WAL_FILE)).unwrap().len() as usize,
        frame.len()
    );
    drop(db);

    let db = Db::open(Config::new(d.clone())).unwrap();
    for i in 1..=4u64 {
        assert_eq!(
            db.get(format!("k{i}").as_bytes()).unwrap(),
            Some(format!("v{i}").into_bytes())
        );
    }
    assert_eq!(
        db.put(b"k5", b"v5").unwrap(),
        5,
        "replay must not consume a sequence"
    );
}

#[test]
fn missing_segment_fails_closed() {
    let d = dir("rec-missing");
    let db = Db::open(Config::new(d.clone())).unwrap();
    db.put(b"k1", b"v1").unwrap();
    db.flush().unwrap();
    drop(db);
    std::fs::remove_file(segment_path(&d, 1)).unwrap();
    let err = match Db::open(Config::new(d.clone())) {
        Err(e) => e,
        Ok(_) => panic!("reopen with a missing segment must fail closed"),
    };
    assert!(
        matches!(err, FormatError::Io(_)),
        "missing segment must fail closed: {err:?}"
    );
}

#[test]
fn orphan_segment_reported_not_fatal() {
    let d = dir("rec-orphan");
    let db = Db::open(Config::new(d.clone())).unwrap();
    db.put(b"k1", b"v1").unwrap();
    db.flush().unwrap();
    drop(db);
    // a crash between segment publication and manifest/CURRENT leaves an
    // unreferenced segment — reported, ignored, safe to overwrite later
    std::fs::copy(segment_path(&d, 1), segment_path(&d, 999)).unwrap();

    let current = Current::read(&d.join("CURRENT")).unwrap();
    let manifest = Manifest::read(&manifest_path(&d, current.manifest_generation)).unwrap();
    assert_eq!(orphan_segments(&d, &manifest), vec![999]);

    let db = Db::open(Config::new(d.clone())).unwrap();
    assert_eq!(db.get(b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(
        db.put(b"k2", b"v2").unwrap(),
        2,
        "an orphan must not consume ids or state"
    );
    db.flush().unwrap();
    assert_eq!(db.get(b"k2").unwrap(), Some(b"v2".to_vec()));
    drop(db);
    let db = Db::open(Config::new(d.clone())).unwrap();
    assert_eq!(db.get(b"k1").unwrap(), Some(b"v1".to_vec()));
    assert_eq!(db.get(b"k2").unwrap(), Some(b"v2".to_vec()));
}

#[test]
fn corrupt_manifest_fails_closed() {
    let d = dir("rec-manifest");
    let db = Db::open(Config::new(d.clone())).unwrap();
    db.put(b"k1", b"v1").unwrap();
    db.flush().unwrap();
    drop(db);
    let mut bytes = std::fs::read(manifest_path(&d, 2)).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    std::fs::write(manifest_path(&d, 2), &bytes).unwrap();
    let err = match Db::open(Config::new(d.clone())) {
        Err(e) => e,
        Ok(_) => panic!("reopen with a corrupt manifest must fail closed"),
    };
    assert!(
        matches!(err, FormatError::Corrupt(_)),
        "corrupt manifest must fail closed: {err:?}"
    );
}

#[test]
fn corrupt_wal_with_valid_tail_fails_closed() {
    // KSE-082B verbatim at the Db boundary: damage followed by a valid
    // frame is middle corruption, not a crash tail to truncate.
    let d = dir("rec-082b");
    let db = Db::open(Config::new(d.clone())).unwrap();
    db.put(b"k1", b"v1").unwrap();
    db.put(b"k2", b"v2").unwrap();
    drop(db);
    let mut bytes = std::fs::read(d.join(WAL_FILE)).unwrap();
    bytes[23] ^= 0x01; // first frame's op byte (19-byte header + u32 entry count)
    std::fs::write(d.join(WAL_FILE), &bytes).unwrap();
    let err = match Db::open(Config::new(d.clone())) {
        Err(e) => e,
        Ok(_) => panic!("middle damage + a valid tail must fail closed"),
    };
    assert!(
        matches!(err, FormatError::Corrupt(_)),
        "middle damage + valid tail must fail closed: {err:?}"
    );
}

fn durable_files(
    path: &std::path::Path,
) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name() != "CURRENT" && entry.file_type().unwrap().is_file())
        .map(|entry| (entry.file_name(), std::fs::read(entry.path()).unwrap()))
        .collect()
}

#[test]
fn existing_store_with_missing_or_unreadable_current_is_left_intact() {
    for (flush, unreadable) in [(true, false), (false, false), (true, true), (false, true)] {
        let path = dir("rec-current-unavailable");
        let db = Db::open(Config::new(path.clone())).unwrap();
        db.put(b"ordinary", b"value").unwrap();
        db.put(b"mt/posting", b"derived").unwrap();
        if flush {
            db.flush().unwrap();
        }
        drop(db);

        let current_path = path.join("CURRENT");
        let current = std::fs::read(&current_path).unwrap();
        assert_eq!(Current::decode(&current).unwrap().format_version, 2);
        let before = durable_files(&path);
        let staging = path.join(".compact-staging-interrupted");
        let staged = staging.join("unpublished");
        if unreadable {
            std::fs::create_dir(&staging).unwrap();
            std::fs::write(&staged, b"preserve until the root is validated").unwrap();
        }
        std::fs::remove_file(&current_path).unwrap();
        if unreadable {
            // A directory at the exact root path produces a real non-NotFound read failure.
            std::fs::create_dir(&current_path).unwrap();
            assert_ne!(
                std::fs::read(&current_path).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
        }

        let result = Db::open(Config::new(path.clone()));
        if unreadable {
            assert!(matches!(result, Err(FormatError::Io(_))));
            assert!(current_path.is_dir());
            std::fs::remove_dir(&current_path).unwrap();
        } else {
            assert!(matches!(result, Err(FormatError::Corrupt(_))));
            assert!(!current_path.exists());
        }
        assert_eq!(durable_files(&path), before);
        assert_eq!(staged.is_file(), unreadable);

        std::fs::write(&current_path, &current).unwrap();
        let db = Db::open(Config::new(path.clone())).unwrap();
        assert!(!staged.exists());
        assert_eq!(
            db.get(b"ordinary").unwrap().as_deref(),
            Some(b"value".as_slice())
        );
        assert_eq!(
            db.get(b"mt/posting").unwrap().as_deref(),
            Some(b"derived".as_slice())
        );
        assert_eq!(Current::read(&current_path).unwrap().format_version, 2);
    }
}

#[test]
fn open_resumes_only_a_verified_empty_initial_publication() {
    let path = dir("rec-interrupted-init");
    drop(Db::open(Config::new(path.clone())).unwrap());
    // Reproduce the on-disk boundary before initial CURRENT publication and WAL creation.
    let current_path = path.join("CURRENT");
    let manifest = std::fs::read(manifest_path(&path, 1)).unwrap();
    let staged_current = path.join(".CURRENT.tmp.1");
    let current = std::fs::read(&current_path).unwrap();
    for length in [0, 5, current.len()] {
        std::fs::remove_file(&current_path).unwrap();
        std::fs::remove_file(path.join(WAL_FILE)).unwrap();
        std::fs::write(&staged_current, &current[..length]).unwrap();

        let db = Db::open(Config::new(path.clone())).unwrap();
        assert_eq!(db.last_seq(), 0);
        assert_eq!(Current::read(&current_path).unwrap().format_version, 1);
        assert_eq!(std::fs::read(manifest_path(&path, 1)).unwrap(), manifest);
    }

    // A later-format staging file is evidence of a store, never a genesis candidate.
    std::fs::remove_file(&current_path).unwrap();
    std::fs::remove_file(path.join(WAL_FILE)).unwrap();
    std::fs::write(&staged_current, Current::new(2, 1).encode()).unwrap();
    let before = durable_files(&path);
    assert!(matches!(
        Db::open(Config::new(path.clone())),
        Err(FormatError::Corrupt(_))
    ));
    assert!(!current_path.exists());
    assert_eq!(durable_files(&path), before);
}
