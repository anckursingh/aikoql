//! SCALE-04: key-range pruning across L0 segments and non-routable manifests.
mod common;

use aikoql_storage_v2::db::{Config, Db};
use common::dir;

#[test]
fn disjoint_l0_segments_are_pruned_on_point_and_batch_reads() {
    let mut config = Config::new(dir("scale04-l0-pruning"));
    config.l0_compact_trigger = 0;
    let db = Db::open(config).unwrap();
    for i in 0..8u8 {
        db.put(format!("key-{i}").as_bytes(), &[i]).unwrap();
        db.flush().unwrap();
    }
    assert_eq!(db.stats().segments.count, 8);

    // Single-key read examines only the single covering L0 segment.
    let before = db.read_path_stats();
    assert_eq!(db.get(b"key-3").unwrap(), Some(vec![3]));
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        1
    );

    // Gap key examines zero L0 segments.
    let before = db.read_path_stats();
    assert_eq!(db.get(b"key-3a").unwrap(), None);
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        0
    );

    // Two-key batch examines only the two covering L0 segments.
    let before = db.read_path_stats();
    assert_eq!(
        db.get_many(&[b"key-1".as_slice(), b"key-6".as_slice()])
            .unwrap(),
        vec![Some(vec![1]), Some(vec![6])]
    );
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        2
    );
}

#[test]
fn trailing_l0_segments_are_pruned_when_compacted_l1_exists() {
    let mut config = Config::new(dir("scale04-l0-after-l1"));
    config.l0_compact_trigger = 0;
    config.merge_chunk_bytes = 1;
    let db = Db::open(config).unwrap();
    for i in 0..4u8 {
        db.put(format!("a-{i}").as_bytes(), &[i]).unwrap();
        db.flush().unwrap();
    }
    db.compact().unwrap();

    // Add 4 disjoint trailing L0 segments outside the a-* range.
    for i in 0..4u8 {
        db.put(format!("z-{i}").as_bytes(), &[i]).unwrap();
        db.flush().unwrap();
    }

    // Reading a-0 should only examine its single L1 chunk, skipping all 4 disjoint L0s.
    let before = db.read_path_stats();
    assert_eq!(db.get(b"a-0").unwrap(), Some(vec![0]));
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        1
    );
}
