//! SCALE-07 (k-way merge scan) and SCALE-08 (online resharding & migration report).
mod common;

use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::shard::ShardedDb;
use common::dir;

#[test]
fn scan_prefix_merges_shards_in_sorted_order_with_limit() {
    let root = dir("scale07-scan-merge");
    let mut cfg = Config::new(root.clone());
    cfg.l0_compact_trigger = 0;
    let db = ShardedDb::open(&root, 4, &cfg).unwrap();

    for i in 0..40u32 {
        db.put(
            format!("user:{i:03}").as_bytes(),
            format!("val-{i}").as_bytes(),
        )
        .unwrap();
        db.put(format!("other:{i:03}").as_bytes(), b"x").unwrap();
    }
    db.flush_all().unwrap();

    let rows = db.scan_prefix(b"user:", 15).unwrap();
    assert_eq!(rows.len(), 15);
    for (idx, (k, v)) in rows.iter().enumerate() {
        assert_eq!(k, format!("user:{idx:03}").as_bytes());
        assert_eq!(v, format!("val-{idx}").as_bytes());
    }

    assert!(db.scan_prefix(b"user:", 0).unwrap().is_empty());
}

#[test]
fn reshard_moves_only_remapped_keys_and_preserves_every_value() {
    let src_root = dir("scale08-reshard-src");
    let dst_root = dir("scale08-reshard-dst");
    let mut cfg = Config::new(src_root.clone());
    cfg.l0_compact_trigger = 0;
    let src = ShardedDb::open(&src_root, 4, &cfg).unwrap();

    for i in 0..200u32 {
        src.put(
            format!("rec:{i:04}").as_bytes(),
            format!("payload-{i}").as_bytes(),
        )
        .unwrap();
    }
    src.flush_all().unwrap();

    let (dst, report) = src.reshard(&dst_root, 6, &cfg).unwrap();
    assert_eq!(report.from_shards, 4);
    assert_eq!(report.to_shards, 6);
    assert_eq!(report.total_keys_scanned, 200);
    assert_eq!(report.keys_moved + report.keys_kept_same_shard, 200);
    assert!(report.keys_moved > 0);
    assert!(report.keys_kept_same_shard > 0);

    for i in 0..200u32 {
        assert_eq!(
            dst.get(format!("rec:{i:04}").as_bytes()).unwrap(),
            Some(format!("payload-{i}").into_bytes())
        );
    }
}
