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
fn first_posting_fences_sync_and_group_commit_writers_before_wal_append() {
    for mode in [DurabilityMode::Sync, DurabilityMode::GroupCommit] {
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

    for frame in leader.log_since(0, 4).unwrap() {
        let bytes = encode_frame(frame.seq, &frame.ops).unwrap();
        let wanted = if frame.seq == 1 { 1 } else { 2 };
        assert_eq!(u16::from_le_bytes(bytes[4..6].try_into().unwrap()), wanted);
        let (wire, _) = decode_frame(&bytes).unwrap();
        follower.apply_replicated(wire.seq, &wire.ops).unwrap();
        assert_eq!(version(&follower_path), wanted);
    }

    for key in posting_keys {
        assert_eq!(follower.get(key).unwrap().as_deref(), Some(b"value".as_slice()));
    }
    drop(follower);
    let follower = Db::open(Config::new(follower_path.clone())).unwrap();
    assert_eq!(follower.get(b"mt/posting").unwrap().as_deref(), Some(b"value".as_slice()));

    // Both flush and compaction publish a new CURRENT.
    leader.flush().unwrap();
    leader.write(&[Op::Delete(b"mp/posting".to_vec())]).unwrap();
    leader.flush().unwrap();
    leader.compact().unwrap();
    assert_eq!(version(&leader_path), 2);

    let snapshot = dir("temporal-writer-snapshot");
    let info = leader.snapshot_to(&snapshot).unwrap();
    assert_eq!(version(&snapshot), 2);
    assert_eq!(SnapshotMarker::read(&snapshot.join(format!("SNAPSHOT-{:06}", info.generation))).unwrap().format_version, 2);
    let restored_path = dir("temporal-writer-restored");
    let restored = restore_from(&snapshot, restored_path.clone()).unwrap();
    assert_eq!(version(&restored_path), 2);
    assert_eq!(restored.get(b"mp/posting").unwrap(), None);
    assert_eq!(restored.get(b"mte/posting").unwrap().as_deref(), Some(b"value".as_slice()));
}
