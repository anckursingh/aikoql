//! SCALE-10: reproducible single-shard vs multi-shard benchmark harness.
mod common;

use std::time::Instant;

use aikoql_storage_v2::db::Config;
use aikoql_storage_v2::shard::ShardedDb;
use common::dir;

fn percentile(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn measure_config(name: &str, shard_count: u16, keys: u32, reads: u32) {
    let root = dir(name);
    let mut cfg = Config::new(root.clone());
    cfg.l0_compact_trigger = 0;
    let db = ShardedDb::open(&root, shard_count, &cfg).unwrap();

    let t_write = Instant::now();
    for i in 0..keys {
        db.put(
            format!("obj:{i:06}").as_bytes(),
            b"payload-value-0123456789",
        )
        .unwrap();
    }
    db.flush_all().unwrap();
    let write_s = t_write.elapsed().as_secs_f64();

    let mut latencies_ns = Vec::with_capacity(reads as usize);
    let t_read = Instant::now();
    for i in 0..reads {
        let idx = (i.wrapping_mul(2_654_435_761)) % keys;
        let k = format!("obj:{idx:06}");
        let s = Instant::now();
        let val = db.get(k.as_bytes()).unwrap();
        latencies_ns.push(s.elapsed().as_nanos());
        assert!(val.is_some());
    }
    let read_s = t_read.elapsed().as_secs_f64();
    latencies_ns.sort_unstable();

    let summary = db.summary();
    eprintln!(
        "SCALE10 shards={shard_count} keys={keys} write_ops_s={:.0} read_ops_s={:.0} \
         p50_us={:.1} p95_us={:.1} p99_us={:.1} total_dir_bytes={} max_shard_dir_bytes={} segs={}",
        keys as f64 / write_s.max(1e-6),
        reads as f64 / read_s.max(1e-6),
        percentile(&latencies_ns, 0.50) as f64 / 1000.0,
        percentile(&latencies_ns, 0.95) as f64 / 1000.0,
        percentile(&latencies_ns, 0.99) as f64 / 1000.0,
        summary.total_directory_bytes,
        summary.max_shard_directory_bytes,
        summary.total_segments,
    );
    assert_eq!(summary.shard_count, usize::from(shard_count));
}

#[test]
fn multi_shard_benchmark_harness_1_vs_8_shards() {
    let keys = 2_000u32;
    let reads = 1_000u32;
    measure_config("scale10-1shard", 1, keys, reads);
    measure_config("scale10-8shard", 8, keys, reads);
}
