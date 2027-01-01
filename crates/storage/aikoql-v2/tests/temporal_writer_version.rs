mod common;

use aikoql_storage_v2::db::{Config, Db, DurabilityMode};
use aikoql_storage_v2::format::Current;
use aikoql_storage_v2::snapshot::{restore_from, SnapshotMarker};
use aikoql_storage_v2::wal::{decode_frame, encode_frame, Op};
use common::dir;
use std::path::Path;

fn version(path: &Path) -> u16 {
    Current::read(&path.join("CURRENT")).unwrap().format_version
}

#[test]
fn first_posting_fences_all_durability_modes_before_wal_append() {
    for mode in [
        DurabilityMode::Sync,
        DurabilityMode::GroupCommit,
        DurabilityMode::Async,
    ] {
        let path = dir("temporal-writer-order");
        let mut config = Config::new(path.clone());
        config.durability = mode;
        config.wal_fail_next = true;
        let db = Db::open(config).unwrap();
        assert_eq!(version(&path), 1);

        assert!(db.put(b"mt/posting", b"uncommitted").is_err());
        assert_eq!(db.last_seq(), 0);
        assert_eq!(version(&path), 2);
        drop(db);

        let db = Db::open(Config::new(path.clone())).unwrap();
        assert_eq!(db.get(b"mt/posting").unwrap(), None);
        db.put(b"ordinary", b"value").unwrap();
        assert_eq!(db.last_seq(), 1);
        assert_eq!(version(&path), 2);
    }
}

#[test]
fn posting_replication_and_snapshot_keep_the_writer_fence() {
    let leader_path = dir("temporal-writer-leader");
    let mut config = Config::new(leader_path.clone());
    config.retain_log = true;
    config.compact_background = false;
    let leader = Db::open(config).unwrap();
    leader.put(b"mt-unrelated", b"value").unwrap();
    assert_eq!(version(&leader_path), 1);
    let follower_path = dir("temporal-writer-follower");
    let follower = Db::open(Config::new(follower_path.clone())).unwrap();

    let posting_keys: [&[u8]; 3] = [b"mt/posting", b"mte/posting", b"mp/posting"];
    for key in posting_keys {
        leader.put(key, b"value").unwrap();
    }

    // Send retained frames after flush has removed them from the active WAL.
    leader.flush().unwrap();
    assert_eq!(version(&leader_path), 2);
    for frame in leader.log_since(0, 4).unwrap() {
        let bytes = encode_frame(frame.seq, &frame.ops).unwrap();
        let wanted = if frame.seq == 1 { 1 } else { 2 };
        assert_eq!(u16::from_le_bytes(bytes[4..6].try_into().unwrap()), wanted);
        let (wire, _) = decode_frame(&bytes).unwrap();
        follower.apply_replicated(wire.seq, &wire.ops).unwrap();
        assert_eq!(version(&follower_path), wanted);
    }

    for key in posting_keys {
        assert_eq!(
            follower.get(key).unwrap().as_deref(),
            Some(b"value".as_slice())
        );
    }
    let active_snapshot = dir("temporal-writer-active-wal");
    let info = follower.snapshot_to(&active_snapshot).unwrap();
    assert_eq!(version(&active_snapshot), 2);
    assert_eq!(info.last_seq, 4);
    let active_restored = restore_from(
        &active_snapshot,
        dir("temporal-writer-active-restored").join("db"),
    )
    .unwrap();
    assert_eq!(active_restored.last_seq(), 4);
    assert_eq!(
        active_restored.get(b"mp/posting").unwrap().as_deref(),
        Some(b"value".as_slice())
    );

    drop(follower);
    let follower = Db::open(Config::new(follower_path.clone())).unwrap();
    assert_eq!(
        follower.get(b"mt/posting").unwrap().as_deref(),
        Some(b"value".as_slice())
    );

    // Compaction publishes another CURRENT after the posting is deleted.
    leader.write(&[Op::Delete(b"mp/posting".to_vec())]).unwrap();
    leader.flush().unwrap();
    leader.compact().unwrap();
    assert_eq!(version(&leader_path), 2);

    let snapshot = dir("temporal-writer-snapshot");
    let info = leader.snapshot_to(&snapshot).unwrap();
    assert_eq!(version(&snapshot), 2);
    assert_eq!(
        SnapshotMarker::read(&snapshot.join(format!("SNAPSHOT-{:06}", info.generation)))
            .unwrap()
            .format_version,
        2
    );
    let restored_path = dir("temporal-writer-restored").join("db");
    let restored = restore_from(&snapshot, restored_path.clone()).unwrap();
    assert_eq!(version(&restored_path), 2);
    assert_eq!(restored.get(b"mp/posting").unwrap(), None);
    assert_eq!(
        restored.get(b"mte/posting").unwrap().as_deref(),
        Some(b"value".as_slice())
    );
}

#[test]
fn failed_fence_leaves_postings_and_wal_untouched() {
    for mode in [
        DurabilityMode::Sync,
        DurabilityMode::GroupCommit,
        DurabilityMode::Async,
    ] {
        let path = dir("temporal-writer-fence-fail");
        let mut config = Config::new(path.clone());
        config.durability = mode;
        let db = Db::open(config).unwrap();
        let temp = path.join(format!(".CURRENT.tmp.{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let wal = path.join(aikoql_storage_v2::db::WAL_FILE);
        let before = std::fs::read(&wal).unwrap();

        assert!(db.put(b"mp/posting", b"value").is_err());
        assert_eq!(version(&path), 1);
        assert_eq!(db.last_seq(), 0);
        assert_eq!(std::fs::read(wal).unwrap(), before);
        assert_eq!(db.get(b"mp/posting").unwrap(), None);

        std::fs::remove_dir(temp).unwrap();
        db.put(b"mp/posting", b"value").unwrap();
        assert_eq!(db.last_seq(), 1);
        assert_eq!(version(&path), 2);
    }
}

#[test]
fn object_put_at_reserved_key_also_fences_the_store() {
    let path = dir("temporal-writer-object");
    let mut config = Config::new(path.clone());
    config.retain_log = true;
    let db = Db::open(config).unwrap();
    let oid = db.create_object().unwrap();
    assert_eq!(version(&path), 1);
    let seq = db.put_object(oid, b"mte/posting", b"body").unwrap();
    assert_eq!(version(&path), 2);
    let frames = db.log_since(seq - 1, 1).unwrap();
    assert!(matches!(frames[0].ops.as_slice(), [Op::PutObject(_, _, _)]));
    let bytes = encode_frame(seq, &frames[0].ops).unwrap();
    assert_eq!(u16::from_le_bytes(bytes[4..6].try_into().unwrap()), 2);
}

#[test]
fn legacy_posting_wal_is_upgraded_on_open() {
    use aikoql_storage_v2::db::WAL_FILE;
    use aikoql_storage_v2::format::checksum8;

    let path = dir("temporal-writer-legacy");
    drop(Db::open(Config::new(path.clone())).unwrap());
    // The v1 raw writer used the same batch layout for every key.
    let mut bytes = encode_frame(1, &[Op::Put(b"mt/old".to_vec(), b"value".to_vec())]).unwrap();
    bytes[4..6].copy_from_slice(&1u16.to_le_bytes());
    let payload_end = bytes.len() - 8;
    let checksum = checksum8(&bytes[..payload_end]);
    bytes[payload_end..].copy_from_slice(&checksum);
    std::fs::write(path.join(WAL_FILE), bytes).unwrap();

    let db = Db::open(Config::new(path.clone())).unwrap();
    assert_eq!(
        db.get(b"mt/old").unwrap().as_deref(),
        Some(b"value".as_slice())
    );
    assert_eq!(version(&path), 2);
}

#[test]
fn restoring_snapshot_with_no_remaining_postings_carries_the_fence() {
    let source_path = dir("temporal-writer-empty-source");
    let source = Db::open(Config::new(source_path)).unwrap();
    source.put(b"mt/posting", b"value").unwrap();
    source.delete(b"mt/posting").unwrap();
    assert!(source.scan(b"").unwrap().is_empty());
    let snapshot = dir("temporal-writer-empty-snapshot");
    source.snapshot_to(&snapshot).unwrap();

    let path = dir("temporal-writer-empty-existing");
    let target = Db::open(Config::new(path.clone())).unwrap();
    assert_eq!(version(&path), 1);
    target.restore_from_dir(&snapshot).unwrap();
    assert_eq!(version(&path), 2);
    assert_eq!(target.last_seq(), 0);
}

#[test]
fn legacy_stores_fence_posting_bytes_hidden_from_raw_scans() {
    for typed in [false, true] {
        let path = dir("temporal-writer-legacy-hidden");
        let mut config = Config::new(path.clone());
        config.compact_background = false;
        let db = Db::open(config.clone()).unwrap();
        let key = b"mt/legacy";
        if typed {
            let oid = db.create_object().unwrap();
            db.put_object(oid, key, b"value").unwrap();
            db.flush().unwrap();
        } else {
            db.put(key, b"value").unwrap();
            db.flush().unwrap();
            db.delete(key).unwrap();
            db.flush().unwrap();
        }
        assert!(db.scan(b"mt/").unwrap().is_empty());
        drop(db);

        // Segment bytes and the manifest layout are shared with the v1 writer.
        let current_path = path.join("CURRENT");
        let current = Current::read(&current_path).unwrap();
        Current::publish(&current_path, &Current::new(1, current.manifest_generation)).unwrap();
        let db = Db::open(config).unwrap();
        assert_eq!(version(&path), 2);
        assert!(db.scan(b"mt/").unwrap().is_empty());
    }
}

#[test]
fn deletes_in_a_reserved_namespace_are_fenced() {
    let path = dir("temporal-writer-delete");
    let db = Db::open(Config::new(path.clone())).unwrap();
    db.delete(b"mte/posting").unwrap();
    assert_eq!(version(&path), 2);
    assert_eq!(db.get(b"mte/posting").unwrap(), None);
}
