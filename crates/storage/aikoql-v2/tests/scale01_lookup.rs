//! SCALE-01: structural baseline for direct and generic point reads.
mod common;

use aikoql_storage_v2::db::{Config, Db};
use aikoql_storage_v2::identity::ObjectId;
use common::dir;

fn seeded_db() -> (Db, ObjectId) {
    let mut config = Config::new(dir("scale01-lookup"));
    config.l0_compact_trigger = 0;
    let db = Db::open(config).unwrap();
    let mut newest = ObjectId([0; 16]);
    for i in 0..8u8 {
        let mut bytes = [0; 16];
        bytes[0] = i;
        let oid = ObjectId(bytes);
        if i == 7 {
            newest = oid;
        }
        db.put_object(oid, format!("key-{i}").as_bytes(), &[i])
            .unwrap();
        if i == 0 {
            db.put(b"generic-0", b"v").unwrap();
        }
        db.flush().unwrap();
    }
    (db, newest)
}

#[test]
fn direct_and_generic_reads_report_their_segment_work() {
    let (db, newest) = seeded_db();
    let before = db.object_lookup_stats();
    assert_eq!(db.get_object(newest, b"key-7").unwrap(), Some(vec![7]));
    let after = db.object_lookup_stats();
    assert_eq!(after.calls - before.calls, 1);
    assert_eq!(after.segment_id_checks - before.segment_id_checks, 0);
    assert_eq!(
        after.segment_index_lookups - before.segment_index_lookups,
        1
    );
    assert_eq!(
        after.fallback_segment_checks - before.fallback_segment_checks,
        0
    );
    assert_eq!(db.stats().object_lookup, after);

    let before_fallback = db.object_lookup_stats();
    assert_eq!(db.get_object(newest, b"missing").unwrap(), None);
    let after_fallback = db.object_lookup_stats();
    assert_eq!(after_fallback.calls - before_fallback.calls, 1);
    // SCALE-05 prunes every segment whose key range excludes b"missing".
    assert_eq!(
        after_fallback.fallback_segment_checks - before_fallback.fallback_segment_checks,
        0
    );

    let before_generic = db.read_path_stats();
    assert_eq!(db.get(b"generic-0").unwrap(), Some(b"v".to_vec()));
    let after_generic = db.read_path_stats();
    // SCALE-04 range-skips the 7 newer disjoint L0 segments and index-searches only the covering segment.
    let considered = after_generic.segments_considered - before_generic.segments_considered;
    let range_skipped =
        after_generic.segments_range_skipped - before_generic.segments_range_skipped;
    let index_searched =
        after_generic.segments_index_searched - before_generic.segments_index_searched;
    assert_eq!(considered, 8);
    assert_eq!(range_skipped, 7);
    assert_eq!(index_searched, 1);
    let (identity, replica, placement) = db.directory_resident_bytes();
    eprintln!(
        "SCALE01 segments=8 direct_segment_checks=0 direct_index_lookups=1 generic_segments_considered={considered} generic_range_skipped={range_skipped} generic_index_searched={index_searched} directory_bytes={} segment_index_bytes={}",
        identity + replica + placement,
        db.segment_index_resident_bytes()
    );
}
