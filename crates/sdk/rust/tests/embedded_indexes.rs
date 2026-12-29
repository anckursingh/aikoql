//! Strict correctness, zero-plaintext-leak, thread-leak, and RAM-bound tests
//! for `Embedded::enable_in_memory_indexes` (bounded Tantivy BM25 + HNSW).

use aikoql_sdk::{Embedded, EmbeddedCipher, FindSimilarParams, RememberParams};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::time::Duration;

fn props(title: &str, body: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("title".into(), json!(title));
    m.insert("body".into(), json!(body));
    m
}

fn proc_metric(label: &str) -> Option<usize> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(label) {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn collect_all_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_all_files(&p, out);
            } else {
                out.push(p);
            }
        }
    }
}

#[tokio::test]
async fn bm25_and_hnsw_rank_expose_per_leg_scores_and_write_no_plaintext() {
    let dir = std::env::temp_dir().join(format!(
        "aikoql-emb-idx-rank-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);

    let key = [0x5Au8; 32];
    let db = Embedded::open_encrypted(&dir.to_string_lossy(), key, EmbeddedCipher::Aes256Gcm)
        .expect("open encrypted");

    db.enable_in_memory_indexes(256, 3_000_000)
        .expect("enable bounded in-memory indexes");
    assert!(db.indexes_active());

    let secret_token = "xylophonequantumneedle";
    let target = db
        .remember(RememberParams {
            type_name: "workspace.note".into(),
            properties: Some(props(
                "Rare Note",
                &format!("Contains {secret_token} once."),
            )),
            embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .expect("remember target");

    let _noisy = db
        .remember(RememberParams {
            type_name: "workspace.note".into(),
            properties: Some(props(
                "Long Noisy Note",
                "daily notes daily notes daily notes meeting summary project roadmap",
            )),
            embedding: Some(vec![0.0, 1.0, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .expect("remember noisy");

    db.wait_indexes_caught_up(Duration::from_secs(5))
        .expect("indexes caught up");

    // 1. Text-only BM25 recall exposes positive text_score.
    let txt_hits = db
        .find_similar(FindSimilarParams {
            text: Some(secret_token.into()),
            type_name: Some("workspace.note".into()),
            k: Some(5),
            ..Default::default()
        })
        .await
        .expect("text search");
    assert_eq!(txt_hits.len(), 1, "expected only the rare-term note");
    assert_eq!(txt_hits[0].koid, target.koid);
    assert!(
        txt_hits[0].text_score.unwrap_or(0.0) > 0.0,
        "BM25 text_score must be exposed and positive"
    );

    // 2. Hybrid recall exposes BOTH vector_score (cosine) and text_score alongside RRF score.
    let hybrid_hits = db
        .find_similar(FindSimilarParams {
            text: Some(secret_token.into()),
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            type_name: Some("workspace.note".into()),
            k: Some(5),
            ..Default::default()
        })
        .await
        .expect("hybrid search");
    assert!(!hybrid_hits.is_empty());
    assert_eq!(hybrid_hits[0].koid, target.koid);
    assert_eq!(hybrid_hits[0].fusion_mode.as_deref(), Some("hybrid"));
    assert!(
        hybrid_hits[0].vector_score.unwrap_or(0.0) > 0.99,
        "cosine vector_score should be ~1.0, got {:?}",
        hybrid_hits[0].vector_score
    );
    assert!(
        hybrid_hits[0].text_score.unwrap_or(0.0) > 0.0,
        "text_score should be > 0.0, got {:?}",
        hybrid_hits[0].text_score
    );

    // 3. Zero plaintext leak: secret_token must NOT appear in any file under `dir`.
    let mut files = Vec::new();
    collect_all_files(&dir, &mut files);
    assert!(!files.is_empty(), "store should have encrypted files");
    for f in &files {
        let name = f.to_string_lossy().to_lowercase();
        assert!(
            !name.contains("tantivy") && !name.contains("hnsw") && !name.contains("ckpt"),
            "unexpected plaintext index file on disk: {name}"
        );
        if let Ok(bytes) = fs::read(f) {
            let needle = secret_token.as_bytes();
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle),
                "plaintext token leaked into file {}",
                f.display()
            );
        }
    }

    db.release_indexes();
    assert!(!db.indexes_active());
    drop(db);
    let _ = fs::remove_dir_all(&dir);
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
            properties: Some(props(
                &format!("Note {i}"),
                &format!("bounded memory test body token_{i}"),
            )),
            embedding: Some(vec![(i as f32) * 0.05, 1.0, 0.0, 0.0]),
            ..Default::default()
        })
        .await
        .expect("seed note");
    }

    // Warm up Tantivy's one-time global thread pool and query runtime before
    // sampling the baseline thread count for the repeated leak check.
    db.enable_in_memory_indexes(128, 3_000_000)
        .expect("warmup enable");
    db.wait_indexes_caught_up(Duration::from_secs(5))
        .expect("warmup catch up");
    db.release_indexes();
    let _ = db
        .find_similar(FindSimilarParams {
            text: Some("token_7".into()),
            type_name: Some("workspace.note".into()),
            k: Some(1),
            ..Default::default()
        })
        .await;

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

#[tokio::test]
async fn close_releases_lock_and_wrong_key_still_fails_closed() {
    let dir = std::env::temp_dir().join(format!(
        "aikoql-emb-idx-key-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);

    let key_a = [0x11u8; 32];
    let key_b = [0x22u8; 32];

    {
        let db = Embedded::open_encrypted(&dir.to_string_lossy(), key_a, EmbeddedCipher::Aes256Gcm)
            .expect("open A");
        db.enable_in_memory_indexes(128, 3_000_000)
            .expect("enable A");
        db.remember(RememberParams {
            type_name: "workspace.note".into(),
            properties: Some(props("Locked", "ultra_secret_phrase")),
            ..Default::default()
        })
        .await
        .expect("remember");
        db.wait_indexes_caught_up(Duration::from_secs(5))
            .expect("caught up");
        // Drop WITHOUT calling release_indexes manually: Drop must still join cleanly.
    }

    // Wrong key must fail closed.
    let wrong = Embedded::open_encrypted(&dir.to_string_lossy(), key_b, EmbeddedCipher::Aes256Gcm);
    assert!(wrong.is_err(), "wrong key must fail closed");

    // Correct key reopens immediately (proving lock released) and rebuilds in-RAM index.
    let db = Embedded::open_encrypted(&dir.to_string_lossy(), key_a, EmbeddedCipher::Aes256Gcm)
        .expect("reopen A");
    db.enable_in_memory_indexes(128, 3_000_000)
        .expect("re-enable A");
    db.wait_indexes_caught_up(Duration::from_secs(5))
        .expect("rebuilt caught up");
    let hits = db
        .find_similar(FindSimilarParams {
            text: Some("ultra_secret_phrase".into()),
            type_name: Some("workspace.note".into()),
            k: Some(3),
            ..Default::default()
        })
        .await
        .expect("recall after reopen");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].text_score.unwrap_or(0.0) > 0.0);

    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
