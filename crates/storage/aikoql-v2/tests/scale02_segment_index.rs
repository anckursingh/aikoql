//! SCALE-02: direct placement lookup does no linear segment-ID search.
mod common;

use aikoql_storage_v2::db::{Config, Db};
use aikoql_storage_v2::identity::ObjectId;
use common::dir;

fn assert_direct(db: &Db, oid: ObjectId, key: &[u8], value: u8) {
    let before = db.object_lookup_stats();
    assert_eq!(db.get_object(oid, key).unwrap(), Some(vec![value]));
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
}

#[test]
fn direct_segment_lookup_survives_flush_reopen_and_compaction() {
    let mut config = Config::new(dir("scale02-segment-index"));
    config.l0_compact_trigger = 0;
    let db = Db::open(config.clone()).unwrap();
    let mut oldest = ObjectId([0; 16]);
    let mut newest = ObjectId([0; 16]);
    for i in 0..8u8 {
        let mut bytes = [0; 16];
        bytes[0] = i;
        newest = ObjectId(bytes);
        if i == 0 {
            oldest = newest;
        }
        db.put_object(newest, format!("key-{i}").as_bytes(), &[i])
            .unwrap();
        db.flush().unwrap();
    }
    assert_direct(&db, newest, b"key-7", 7);
    assert_direct(&db, oldest, b"key-0", 0);
    drop(db);

    let db = Db::open(config).unwrap();
    assert!(db.segment_index_resident_bytes() > 16);
    assert_direct(&db, newest, b"key-7", 7);
    assert_direct(&db, oldest, b"key-0", 0);
    db.compact().unwrap();
    assert_direct(&db, newest, b"key-7", 7);
    assert_direct(&db, oldest, b"key-0", 0);
}
