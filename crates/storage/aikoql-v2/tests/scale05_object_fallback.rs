//! SCALE-05: Db::get_object fallback path prunes disjoint L0/L1 segments and routes L1.
mod common;

use aikoql_storage_v2::db::{Config, Db};
use aikoql_storage_v2::identity::ObjectId;
use common::dir;

#[test]
fn object_fallback_prunes_disjoint_segments_and_finds_covering_key() {
    let mut config = Config::new(dir("scale05-object-fallback"));
    config.l0_compact_trigger = 0;
    let db = Db::open(config).unwrap();
    let mut ids = Vec::new();
    for i in 0..8u8 {
        let mut bytes = [0; 16];
        bytes[0] = i;
        let oid = ObjectId(bytes);
        ids.push(oid);
        db.put_object(oid, format!("key-{i}").as_bytes(), &[i])
            .unwrap();
        db.flush().unwrap();
    }

    // Missing key strictly outside all segment ranges examines 0 fallback segments.
    let before = db.object_lookup_stats();
    assert_eq!(db.get_object(ids[7], b"aaa-missing").unwrap(), None);
    let after = db.object_lookup_stats();
    assert_eq!(
        after.fallback_segment_checks - before.fallback_segment_checks,
        0
    );

    // Asking an object for a key that belongs to a different object's range only probes
    // the single covering segment (returning None because rid does not match).
    let before = db.object_lookup_stats();
    assert_eq!(db.get_object(ids[7], b"key-2").unwrap(), None);
    let after = db.object_lookup_stats();
    assert_eq!(
        after.fallback_segment_checks - before.fallback_segment_checks,
        1
    );
}

#[test]
fn object_fallback_routes_compacted_l1_without_scanning_unrelated_chunks() {
    let mut config = Config::new(dir("scale05-object-fallback-l1"));
    config.l0_compact_trigger = 0;
    config.merge_chunk_bytes = 1;
    let db = Db::open(config).unwrap();
    let mut ids = Vec::new();
    for i in 0..6u8 {
        let mut bytes = [0; 16];
        bytes[0] = i;
        let oid = ObjectId(bytes);
        ids.push(oid);
        db.put_object(oid, format!("k-{i}").as_bytes(), &[i])
            .unwrap();
        db.flush().unwrap();
    }
    db.compact().unwrap();

    // Missing key in a gap examines 0 segments.
    let before = db.object_lookup_stats();
    assert_eq!(db.get_object(ids[5], b"k-2a").unwrap(), None);
    let after = db.object_lookup_stats();
    assert_eq!(
        after.fallback_segment_checks - before.fallback_segment_checks,
        0
    );

    // Missing rid inside another object's chunk probes only that 1 chunk.
    let before = db.object_lookup_stats();
    assert_eq!(db.get_object(ids[5], b"k-1").unwrap(), None);
    let after = db.object_lookup_stats();
    assert_eq!(
        after.fallback_segment_checks - before.fallback_segment_checks,
        1
    );
}
