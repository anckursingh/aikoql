//! SCALE-03: a generic point read visits only the matching L1 range.
mod common;

use aikoql_storage_v2::db::{Config, Db};
use aikoql_storage_v2::identity::ObjectId;
use common::dir;

#[test]
fn point_read_routes_to_one_nonoverlapping_compaction_chunk() {
    let mut config = Config::new(dir("scale03-l1-routing"));
    config.l0_compact_trigger = 0;
    config.merge_chunk_bytes = 1;
    let db = Db::open(config.clone()).unwrap();
    for i in 0..8u8 {
        db.put(format!("key-{i}").as_bytes(), &[i]).unwrap();
        db.flush().unwrap();
    }
    db.compact().unwrap();
    assert_eq!(db.stats().segments.count, 8);

    let before = db.read_path_stats();
    assert_eq!(db.get(b"key-0").unwrap(), Some(vec![0]));
    let after = db.read_path_stats();
    assert_eq!(after.segments_considered - before.segments_considered, 1);

    let before_batch = db.read_path_stats();
    assert_eq!(
        db.get_many(&[b"key-0".as_slice(), b"key-7".as_slice()])
            .unwrap(),
        vec![Some(vec![0]), Some(vec![7])]
    );
    let after_batch = db.read_path_stats();
    assert_eq!(
        after_batch.segments_considered - before_batch.segments_considered,
        2
    );

    let before_gap = db.read_path_stats();
    assert_eq!(db.get(b"key-0a").unwrap(), None);
    let after_gap = db.read_path_stats();
    assert_eq!(
        after_gap.segments_considered - before_gap.segments_considered,
        0
    );

    drop(db);
    let db = Db::open(config).unwrap();
    let before = db.read_path_stats();
    assert_eq!(db.get(b"key-7").unwrap(), Some(vec![7]));
    let after = db.read_path_stats();
    assert_eq!(after.segments_considered - before.segments_considered, 1);
}

#[test]
fn newer_l0_put_and_tombstone_shadow_routed_l1() {
    let mut config = Config::new(dir("scale03-l0-shadow"));
    config.l0_compact_trigger = 0;
    config.merge_chunk_bytes = 1;
    let db = Db::open(config).unwrap();
    for i in 0..4u8 {
        db.put(format!("key-{i}").as_bytes(), &[i]).unwrap();
        db.flush().unwrap();
    }
    db.compact().unwrap();
    db.put(b"key-0", b"new").unwrap();
    db.flush().unwrap();
    let before = db.read_path_stats();
    assert_eq!(db.get(b"key-0").unwrap(), Some(b"new".to_vec()));
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        1
    );

    db.delete(b"key-0").unwrap();
    db.flush().unwrap();
    let before = db.read_path_stats();
    assert_eq!(db.get(b"key-0").unwrap(), None);
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        1
    );
}

#[test]
fn equal_key_chunk_boundaries_keep_all_candidates() {
    let mut config = Config::new(dir("scale03-equal-boundary"));
    config.l0_compact_trigger = 0;
    config.merge_chunk_bytes = 1;
    let db = Db::open(config).unwrap();
    for i in 0..4u8 {
        let mut bytes = [0; 16];
        bytes[0] = i;
        db.put_object(ObjectId(bytes), b"shared", &[i]).unwrap();
        db.flush().unwrap();
    }
    db.put(b"shared", b"generic").unwrap();
    db.flush().unwrap();
    db.compact().unwrap();
    assert!(db.stats().segments.count > 1);
    let before = db.read_path_stats();
    assert_eq!(db.get(b"shared").unwrap(), Some(b"generic".to_vec()));
    assert_eq!(
        db.read_path_stats().segments_considered - before.segments_considered,
        db.stats().segments.count
    );
    let before_batch = db.read_path_stats();
    assert_eq!(
        db.get_many(&[b"shared".as_slice()]).unwrap(),
        vec![Some(b"generic".to_vec())]
    );
    assert_eq!(
        db.read_path_stats().segments_considered - before_batch.segments_considered,
        db.stats().segments.count
    );
}
