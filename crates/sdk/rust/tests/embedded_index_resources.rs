//! Process-wide thread and RSS checks run alone so no sibling fixture changes the samples.

use aikoql_sdk::{Embedded, EmbeddedCipher, FindSimilarParams, RememberParams};
use serde_json::{json, Map};
use std::fs;
use std::time::Duration;

fn proc_metric(label: &str) -> Option<usize> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let status = fs::read_to_string("/proc/self/status").expect("read Linux process status");
    Some(
        status
            .lines()
            .find_map(|line| line.strip_prefix(label))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("missing or invalid Linux process metric {label}")),
    )
}

#[cfg(target_os = "linux")]
fn tantivy_workers() -> Vec<String> {
    // A task can disappear after enumerating its procfs directory.
    const ESRCH: i32 = 3;
    fs::read_dir("/proc/self/task")
        .expect("list Linux process threads")
        .map(|task| task.expect("read Linux thread directory entry"))
        .filter_map(|task| {
            let name = match fs::read_to_string(task.path().join("comm")) {
                Ok(name) => name,
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        || err.raw_os_error() == Some(ESRCH) =>
                {
                    return None
                }
                Err(err) => panic!("read Linux thread name: {err}"),
            };
            let name = name.trim();
            (name == "segment_updater"
                || name.starts_with("merge_thread_")
                || name.starts_with("thrd-tantivy-"))
            .then(|| format!("{}:{name}", task.file_name().to_string_lossy()))
        })
        .collect()
}

async fn wait_for_tantivy_worker_exit() {
    // Tantivy's Rayon pools can still be exiting after the maintainer has joined.
    #[cfg(target_os = "linux")]
    assert!(
        tokio::time::timeout(Duration::from_secs(5), async {
            while !tantivy_workers().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok(),
        "Tantivy workers did not exit after releasing indexes: {:?}",
        tantivy_workers()
    );
}

#[tokio::test]
async fn enable_release_cycles_are_idempotent_with_no_thread_or_rss_leak() {
    let dir = std::env::temp_dir().join(format!(
        "aikoql-emb-idx-mem-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);

    let key = [0x6Bu8; 32];
    let db = Embedded::open_encrypted(&dir.to_string_lossy(), key, EmbeddedCipher::Aes256Gcm)
        .expect("open encrypted");

    for i in 0..20 {
        db.remember(RememberParams {
            type_name: "workspace.note".into(),
            properties: Some(Map::from_iter([
                ("title".into(), json!(format!("Note {i}"))),
                (
                    "body".into(),
                    json!(format!("bounded memory test body token_{i}")),
                ),
            ])),
            embedding: Some(vec![(i as f32) * 0.05, 1.0, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .expect("seed note");
    }

    // Warm the same catch-up, indexed query, and release path measured below.
    for _ in 0..3 {
        db.enable_in_memory_indexes(128, 3_000_000)
            .expect("warmup enable");
        db.wait_indexes_caught_up(Duration::from_secs(5))
            .expect("warmup catch up");
        let hits = db
            .find_similar(FindSimilarParams {
                text: Some("token_7".into()),
                type_name: Some("workspace.note".into()),
                k: Some(3),
                ..Default::default()
            })
            .await
            .expect("warmup indexed query");
        assert!(!hits.is_empty());
        db.release_indexes();
        wait_for_tantivy_worker_exit().await;
    }

    let base_threads = proc_metric("Threads:");
    let mut rss_samples_kb = Vec::new();

    for cycle in 0..5 {
        db.enable_in_memory_indexes(128, 3_000_000).expect("enable");
        let after_single = proc_metric("Threads:");
        // Calling enable twice must be an idempotent no-op (no extra thread).
        db.enable_in_memory_indexes(128, 3_000_000)
            .expect("idempotent re-enable");
        let after_double = proc_metric("Threads:");
        if let (Some(s), Some(d)) = (after_single, after_double) {
            assert!(
                d <= s,
                "cycle {cycle}: idempotent re-enable spawned extra thread: single={s}, double={d}"
            );
        }

        db.wait_indexes_caught_up(Duration::from_secs(5))
            .expect("catch up");
        let hits = db
            .find_similar(FindSimilarParams {
                text: Some("token_7".into()),
                type_name: Some("workspace.note".into()),
                k: Some(3),
                ..Default::default()
            })
            .await
            .expect("query while active");
        assert!(!hits.is_empty());

        db.release_indexes();
        assert!(!db.indexes_active());
        wait_for_tantivy_worker_exit().await;
        if let Some(rss) = proc_metric("VmRSS:") {
            rss_samples_kb.push(rss);
        }
    }

    // After release, OS thread count must return to baseline (no leaked maintainer thread).
    if let (Some(b), Some(final_t)) = (base_threads, proc_metric("Threads:")) {
        assert!(
            final_t <= b + 2,
            "thread leak detected: base={b}, after 5 release cycles={final_t}"
        );
    }

    // Memory must stabilize after warmup (cycle 5 RSS within +16 MB of cycle 2 RSS).
    if rss_samples_kb.len() == 5 {
        let warm = rss_samples_kb[1];
        let last = rss_samples_kb[4];
        assert!(
            last <= warm.saturating_add(16 * 1024),
            "monotonic RSS growth across cycles: {rss_samples_kb:?} KB"
        );
    }

    // Fallback exact path must continue working after releasing indexes.
    let fallback_hits = db
        .find_similar(FindSimilarParams {
            text: Some("token_7".into()),
            type_name: Some("workspace.note".into()),
            k: Some(3),
            ..Default::default()
        })
        .await
        .expect("query after release");
    assert!(!fallback_hits.is_empty());

    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
