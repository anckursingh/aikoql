//! SCALE-06: deterministic consistent shard routing and partitioned ShardedDb.
mod common;

use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::identity::ObjectId;
use aikoql_storage_v2::shard::{ShardRouter, ShardedDb};
use common::dir;

#[test]
fn jump_router_is_deterministic_balanced_and_minimizes_reshard_movement() {
    let r8 = ShardRouter::new(8);
    let r9 = ShardRouter::new(9);
    let mut counts = [0usize; 8];
    let mut moved = 0usize;
    let total = 4_000u32;

    for i in 0..total {
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(&i.to_le_bytes());
        let oid = ObjectId(bytes);
        let s8 = r8.shard_for_object(oid);
        assert_eq!(
            s8,
            r8.shard_for_object(oid),
            "routing must be deterministic"
        );
        counts[usize::from(s8.0)] += 1;
        if r9.shard_for_object(oid) != s8 {
            moved += 1;
        }
    }

    // Expected 500 keys per shard; check every shard is within ±25%.
    for c in counts {
        assert!(
            (375..=625).contains(&c),
            "shard balance outside expected range: {counts:?}"
        );
    }
    // Resizing 8 -> 9 should move ~1/9 (~11.1%) of keys, never >20%.
    let move_ratio = moved as f64 / total as f64;
    assert!(
        move_ratio < 0.20,
        "unexpected reshard movement ratio: {move_ratio:.3}"
    );
}

#[test]
fn sharded_db_routes_objects_and_batches_across_isolated_shards_and_reopens() {
    let root = dir("scale06-sharded-db");
    let mut cfg = Config::new(root.clone());
    cfg.l0_compact_trigger = 0;

    let db = ShardedDb::open(&root, 4, &cfg).unwrap();
    let mut oids = Vec::new();
    for i in 0..40u32 {
        let mut bytes = [0u8; 16];
        bytes[..4].copy_from_slice(&i.to_le_bytes());
        let oid = ObjectId(bytes);
        oids.push(oid);
        db.put_object(oid, b"payload", &i.to_le_bytes()).unwrap();
        db.put(format!("k-{i}").as_bytes(), format!("v-{i}").as_bytes())
            .unwrap();
    }
    db.flush_all().unwrap();

    // Verify reads hit the exact owning shard and survive delete.
    for (i, &oid) in oids.iter().enumerate() {
        assert_eq!(
            db.get_object(oid, b"payload").unwrap(),
            Some((i as u32).to_le_bytes().to_vec())
        );
    }
    db.delete(b"k-7").unwrap();
    let keys_owned: Vec<String> = (0..10).map(|i| format!("k-{i}")).collect();
    let key_refs: Vec<&[u8]> = keys_owned.iter().map(|s| s.as_bytes()).collect();
    let batch = db.get_many(&key_refs).unwrap();
    assert_eq!(batch.len(), 10);
    assert_eq!(batch[7], None);
    assert_eq!(batch[0], Some(b"v-0".to_vec()));
    assert_eq!(batch[9], Some(b"v-9".to_vec()));

    let summary = db.summary();
    assert_eq!(summary.shard_count, 4);
    assert_eq!(summary.total_segments, 4);
    assert!(summary.total_directory_bytes > 0);
    assert!(summary.max_shard_directory_bytes < summary.total_directory_bytes);
    assert!(summary.batch_shard_dispatches <= 4);

    // Reopen and confirm every object and generic key still resolves identically.
    drop(db);
    let reopened = ShardedDb::open(&root, 4, &cfg).unwrap();
    assert_eq!(
        reopened.get_object(oids[15], b"payload").unwrap(),
        Some(15u32.to_le_bytes().to_vec())
    );
    assert_eq!(reopened.get(b"k-39").unwrap(), Some(b"v-39".to_vec()));
    assert_eq!(reopened.get(b"k-7").unwrap(), None);

    // Red-team regression (#13 & #7): reopening with wrong shard_count or 0 fails closed.
    drop(reopened);
    assert!(ShardedDb::open(&root, 8, &cfg).is_err());
    assert!(ShardedDb::open(dir("scale06-zero"), 0, &cfg).is_err());
}
