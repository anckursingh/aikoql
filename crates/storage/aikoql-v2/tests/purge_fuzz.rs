//! AK-7 step 2 — seeded fuzz of `storage_purge`: random puts, overwrites, deletes, compactions and checkpoints over many
//! small flushes, then a purge. Afterwards no file of the store holds a value that was deleted or overwritten, every live
//! key reads its newest value, and both hold again after a reopen. `AIKOQL_TEST_SEED` replays one seed.

mod common;

use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::engine::{AikoqlStorageEngineV2, StorageAdminApi};
use std::collections::HashMap;
use std::path::Path;

fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    }
}

fn files_holding(dir: &Path, needle: &[u8]) -> Vec<String> {
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if std::fs::read(&p).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
            {
                hits.push(p.display().to_string());
            }
        }
    }
    hits
}

fn open(d: &Path, retain: bool) -> AikoqlStorageEngineV2 {
    let mut cfg = Config::new(d.to_path_buf());
    cfg.retain_log = retain; // a leader with consumers: flushed frames go to rlog/ first
    cfg.memtable_bytes = 512; // many flushes: values spread over many segments before the purge
    AikoqlStorageEngineV2::open_with_config(cfg).unwrap()
}

fn run(seed: u64, retain: bool) {
    use aikoql_kernel::storage::store::{StorageEngine, WriteBatch};
    let d = common::dir(&format!("purge-fuzz-{seed}-{retain}"));
    let mut next = rng(seed);
    let mut live: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut dead: Vec<Vec<u8>> = Vec::new();
    {
        let e = open(&d, retain);
        for n in 0..400u64 {
            let key = format!("k{:02}", next() % 40).into_bytes();
            let mut b = WriteBatch::new();
            match next() % 10 {
                0..=5 => {
                    let v = format!("V{seed}x{n}MARK").into_bytes();
                    b.put(key.clone(), v.clone());
                    e.write_batch(&b).unwrap();
                    dead.extend(live.insert(key, v));
                }
                6 | 7 => {
                    b.del(key.clone());
                    e.write_batch(&b).unwrap();
                    dead.extend(live.remove(&key));
                }
                8 => {
                    e.storage_compact().unwrap();
                }
                _ => {
                    e.storage_checkpoint().unwrap();
                }
            }
        }
        e.storage_purge().unwrap();
        if retain {
            e.db().release_log(e.db().last_seq()).unwrap(); // every consumer has every frame
        }
        for v in &dead {
            let held = files_holding(&d, v);
            assert!(
                held.is_empty(),
                "seed {seed}: a purged value {} is still in {held:?}",
                String::from_utf8_lossy(v)
            );
        }
        for (k, v) in &live {
            assert_eq!(
                e.get(k).unwrap().as_ref(),
                Some(v),
                "seed {seed}: live key changed"
            );
        }
    }
    let e = open(&d, retain);
    for (k, v) in &live {
        assert_eq!(
            e.get(k).unwrap().as_ref(),
            Some(v),
            "seed {seed}: live key changed after a reopen"
        );
    }
    for v in &dead {
        assert!(
            files_holding(&d, v).is_empty(),
            "seed {seed}: a purged value came back after a reopen"
        );
    }
}

#[test]
fn a_purge_leaves_no_deleted_or_overwritten_value_in_any_file_and_keeps_every_live_key() {
    match std::env::var("AIKOQL_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        Some(seed) => [false, true].into_iter().for_each(|r| run(seed, r)),
        None => (1..=12).for_each(|seed| [false, true].into_iter().for_each(|r| run(seed, r))),
    }
}
