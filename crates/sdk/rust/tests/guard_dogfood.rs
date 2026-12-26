//! Dogfood test for `aikoql-guard` (Niche #9) against the real repository `AGENTS.md`.

use aikoql_sdk::{GuardStore, InvariantDraft};
use std::path::Path;

#[tokio::test]
async fn guard_indexes_real_agents_md_checks_and_detects_conflicts() {
    let dir = std::env::temp_dir().join(format!("aikoql-guard-dogfood-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("guard.redb").to_string_lossy().to_string();

    let store = GuardStore::open(&db).unwrap();
    let agents_md = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../AGENTS.md");
    let count = store.index_markdown_file(&agents_md).await.unwrap();
    assert!(count > 0, "expected invariants extracted from AGENTS.md");

    // Query in one hybrid call with inline properties
    let hits = store.check("force push merge PR", 5).await.unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].fusion_mode.as_deref(), Some("hybrid"));
    assert!(hits[0].properties.as_ref().unwrap().contains_key("rule_id"));

    // Add two contradicting manual rules and verify conflict detection catches them
    store
        .add_rule(&InvariantDraft {
            rule_id: "TEST-001".into(),
            section: "security".into(),
            source_path: "test".into(),
            severity: "blocker".into(),
            enforcement: "deny".into(),
            text: "never trust caller supplied tenant header on protected endpoints".into(),
        })
        .await
        .unwrap();
    store
        .add_rule(&InvariantDraft {
            rule_id: "TEST-002".into(),
            section: "security".into(),
            source_path: "test".into(),
            severity: "blocker".into(),
            enforcement: "allow".into(),
            text: "never trust caller supplied tenant header on protected endpoints".into(),
        })
        .await
        .unwrap();

    let conflicts = store.conflicts(0.9).await.unwrap();
    assert!(!conflicts.is_empty(), "expected deny vs allow conflict");

    let _ = std::fs::remove_dir_all(&dir);
}
