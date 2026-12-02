//! A read concurrent with a flush sees exactly what a read before or after it sees. Found by AK-7 (an erasure purge
//! flushes while the kernel reads): phase A took the immutables out of the state and phase B wrote them with no lock,
//! so a read in between found the keys in neither the memtables nor the segments and answered "missing" (a live record
//! read as NotFound under the kernel's write lock). Seeded rounds (`AIKOQL_TEST_SEED` replays one): live keys that only
//! the flushing memtable holds are never missed by `get`, `get_many` or `scan`; an overwritten or deleted value whose
//! newer version is being flushed never shows.

mod common;

use aikoql_storage_v2::db::{Config, Db};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    }
}

fn round(seed: u64) {
    let d = common::dir(&format!("flush-vis-{seed}"));
    let mut c = Config::new(d);
    c.compact_background = false;
    let db = Arc::new(Db::open(c).unwrap());
    let mut next = rng(seed);
    let n = 64 + (next() % 128) as usize;
    let key = |i: usize| format!("k{i:04}").into_bytes();
    // old versions on disk: v1 of every key, and a value for each key that will be deleted
    for i in 0..n {
        db.put(&key(i), b"v1-old").unwrap();
    }
    db.flush().unwrap();
    // newer versions in the memtable only: v2 everywhere but the deleted keys
    let deleted: Vec<usize> = (0..n).filter(|_| next().is_multiple_of(4)).collect();
    for i in 0..n {
        if deleted.contains(&i) {
            db.delete(&key(i)).unwrap();
        } else {
            db.put(&key(i), b"v2-new").unwrap();
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let (db, stop, deleted) = (db.clone(), stop.clone(), deleted.clone());
        std::thread::spawn(move || -> Result<(), String> {
            while !stop.load(Ordering::Relaxed) {
                for i in 0..n {
                    let want: Option<&[u8]> = (!deleted.contains(&i)).then_some(b"v2-new");
                    let got = db.get(&key(i)).unwrap();
                    if got.as_deref() != want {
                        return Err(format!(
                            "get k{i:04}: {:?} instead of {want:?}",
                            got.map(|v| String::from_utf8_lossy(&v).into_owned())
                        ));
                    }
                }
                let keys: Vec<Vec<u8>> = (0..n).map(key).collect();
                let refs: Vec<&[u8]> = keys.iter().map(|k| k.as_slice()).collect();
                let many = db.get_many(&refs).unwrap();
                for (i, got) in many.iter().enumerate() {
                    let want: Option<&[u8]> = (!deleted.contains(&i)).then_some(b"v2-new");
                    if got.as_deref() != want {
                        return Err(format!("get_many k{i:04}: {got:?}"));
                    }
                }
                let rows = db.scan(b"k").unwrap();
                if rows.len() != n - deleted.len() || rows.iter().any(|(_, v)| v != b"v2-new") {
                    return Err(format!(
                        "scan: {} rows, expected {}",
                        rows.len(),
                        n - deleted.len()
                    ));
                }
            }
            Ok(())
        })
    };
    db.flush().unwrap();
    stop.store(true, Ordering::Relaxed);
    if let Err(e) = reader.join().unwrap() {
        panic!("seed {seed}: a read during the flush saw {e}");
    }
}

#[test]
fn a_read_during_a_flush_never_misses_a_live_key_nor_sees_an_older_value() {
    match std::env::var("AIKOQL_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        Some(seed) => round(seed),
        None => (1..=30).for_each(round),
    }
}
