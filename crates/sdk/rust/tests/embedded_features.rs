//! Integration tests for the expanded Embedded SDK surface:
//! - Full version history (`trace`, `explain`, `get_version`)
//! - AS_OF time-travel (`get_as_of`, `FindSimilarParams.as_of_ms`)
//! - Contradiction tracking (`list_contradictions`)
//! - Hybrid vector + text recall across EncryptedStore reopen
//! - Inline chunk properties & `forget_cascade` for `chunk_of` edges
//! - Tombstone (soft-delete) visibility in `find_similar` and history

use aikoql_sdk::tools::{FindSimilarParams, RelationshipInput, RememberParams};
use aikoql_sdk::{Embedded, EmbeddedCipher};
use serde_json::json;

fn props(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().unwrap().clone()
}

fn temp_db(tag: &str) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("aikoql-sdk-feat-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("db.redb").to_string_lossy().to_string();
    (dir, db)
}

#[tokio::test]
async fn history_explain_and_as_of_roundtrip() {
    let (dir, db) = temp_db("history");
    let emb = Embedded::open(&db).unwrap();

    let v1 = emb
        .remember(RememberParams {
            type_name: "workspace.note".into(),
            properties: Some(props(json!({"title": "Plan", "body": "initial draft"}))),
            ..Default::default()
        })
        .await
        .unwrap();
    let t1_ms = v1.commit_ts >> 16;

    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    let v2 = emb
        .remember(RememberParams {
            type_name: "workspace.note".into(),
            koid: Some(v1.koid.clone()),
            properties: Some(props(json!({"title": "Plan", "body": "revised draft"}))),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(v2.version, 2);

    // trace() keeps count in "versions" and exposes full metadata in "revisions"
    let trace = emb.trace(&v1.koid).await.unwrap();
    assert_eq!(trace["versions"].as_u64().unwrap(), 2);
    let revs = trace["revisions"].as_array().unwrap();
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[0]["version"], 1);
    assert_eq!(revs[0]["op"], "create");
    assert!(revs[0]["parent_version"].is_null());
    assert_eq!(revs[1]["version"], 2);
    assert_eq!(revs[1]["op"], "update");
    assert_eq!(revs[1]["parent_version"], 1);

    // get_version returns full snapshot properties for v1 and v2
    let snap1 = emb.get_version(&v1.koid, 1).await.unwrap();
    assert_eq!(snap1.properties["body"], "initial draft");
    let snap2 = emb.get_version(&v1.koid, 2).await.unwrap();
    assert_eq!(snap2.properties["body"], "revised draft");

    // explain includes full snapshot
    let expl1 = emb.explain(&v1.koid, Some(1)).await.unwrap();
    assert_eq!(expl1["version"], 1);
    assert_eq!(expl1["snapshot"]["properties"]["body"], "initial draft");

    // AS_OF at t1 sees v1, not v2
    let as_of_1 = emb.get_as_of(&v1.koid, t1_ms).await.unwrap().unwrap();
    assert_eq!(as_of_1.version, 1);
    assert_eq!(as_of_1.properties["body"], "initial draft");

    // find_similar with as_of_ms + include_properties returns historical snapshot inline
    let hist_hits = emb
        .find_similar(FindSimilarParams {
            text: Some("draft".into()),
            type_name: Some("workspace.note".into()),
            as_of_ms: Some(t1_ms),
            include_properties: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let hit = hist_hits.iter().find(|h| h.koid == v1.koid).unwrap();
    assert_eq!(hit.fusion_mode.as_deref(), Some("text_only"));
    assert_eq!(
        hit.properties.as_ref().unwrap()["body"],
        json!("initial draft")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn hybrid_embeddings_persist_in_encrypted_store_and_detect_contradictions() {
    let (dir, db) = temp_db("hybrid-enc");
    let key = [0x42u8; 32];

    let (k1, k2) = {
        let emb = Embedded::open_encrypted(&db, key, EmbeddedCipher::Aes256Gcm).unwrap();
        let a = emb
            .remember(RememberParams {
                type_name: "fact".into(),
                properties: Some(props(json!({"body": "server port config", "port": "8080"}))),
                embedding: Some(vec![1.0, 0.0, 0.0, 0.0]),
                ..Default::default()
            })
            .await
            .unwrap();
        let b = emb
            .remember(RememberParams {
                type_name: "fact".into(),
                properties: Some(props(json!({"body": "server port config", "port": "9090"}))),
                embedding: Some(vec![0.99, 0.05, 0.0, 0.0]),
                ..Default::default()
            })
            .await
            .unwrap();
        (a.koid, b.koid)
    };

    // Reopen encrypted store and verify embeddings survived and hybrid recall works
    let emb = Embedded::open_encrypted(&db, key, EmbeddedCipher::Aes256Gcm).unwrap();

    let hybrid = emb
        .find_similar(FindSimilarParams {
            text: Some("server".into()),
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            type_name: Some("fact".into()),
            include_properties: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!hybrid.is_empty());
    assert_eq!(hybrid[0].fusion_mode.as_deref(), Some("hybrid"));
    assert!(hybrid[0].properties.is_some());

    let vec_only = emb
        .find_similar(FindSimilarParams {
            vector: Some(vec![1.0, 0.0, 0.0, 0.0]),
            type_name: Some("fact".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!vec_only.is_empty());
    assert_eq!(vec_only[0].fusion_mode.as_deref(), Some("vector_only"));

    // Contradiction detection finds the two facts disagreeing on "port"
    let contradictions = emb
        .list_contradictions("fact", "port", 0.9, 10, Some(&k1))
        .await
        .unwrap();
    assert!(!contradictions.is_empty(), "expected contradiction on port");
    assert!(contradictions
        .iter()
        .any(|c| (c.koid_a == k1 && c.koid_b == k2) || (c.koid_a == k2 && c.koid_b == k1)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn chunk_search_inline_props_cascade_forget_and_tombstone() {
    let (dir, db) = temp_db("chunks");
    let emb = Embedded::open(&db).unwrap();

    let doc = emb
        .remember(RememberParams {
            type_name: "workspace.doc".into(),
            properties: Some(props(json!({"title": "Spec PDF"}))),
            ..Default::default()
        })
        .await
        .unwrap();
    let chunk = emb
        .remember(RememberParams {
            type_name: "workspace.chunk".into(),
            properties: Some(props(json!({
                "parent_koid": doc.koid,
                "page": 3,
                "line_start": 10,
                "line_end": 18,
                "text": "quantum resistant encryption keys"
            }))),
            relationships: Some(vec![RelationshipInput {
                rel_type: "chunk_of".into(),
                target: doc.koid.clone(),
            }]),
            ..Default::default()
        })
        .await
        .unwrap();

    // Single-call chunk search returns inline properties without N+1 get()
    let hits = emb
        .find_similar(FindSimilarParams {
            text: Some("quantum".into()),
            type_name: Some("workspace.chunk".into()),
            include_properties: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].properties.as_ref().unwrap()["page"], json!(3));
    assert_eq!(
        hits[0].properties.as_ref().unwrap()["parent_koid"],
        json!(doc.koid)
    );

    // Tombstone hides the chunk from find_similar while keeping prior versions readable
    emb.forget(&chunk.koid, "tombstone").await.unwrap();
    let after_tomb = emb
        .find_similar(FindSimilarParams {
            text: Some("quantum".into()),
            type_name: Some("workspace.chunk".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        after_tomb.iter().all(|h| h.koid != chunk.koid),
        "tombstoned chunk should be excluded from find_similar"
    );
    let recovered = emb.get_version(&chunk.koid, 1).await.unwrap();
    assert_eq!(recovered.properties["page"], json!(3));

    // Add a live chunk and verify forget_cascade erases both child and parent
    let chunk2 = emb
        .remember(RememberParams {
            type_name: "workspace.chunk".into(),
            properties: Some(props(json!({
                "parent_koid": doc.koid,
                "page": 4,
                "text": "cascade deletion check"
            }))),
            relationships: Some(vec![RelationshipInput {
                rel_type: "chunk_of".into(),
                target: doc.koid.clone(),
            }]),
            ..Default::default()
        })
        .await
        .unwrap();

    let res = emb
        .forget_cascade(&doc.koid, "erase", "workspace.chunk", "chunk_of")
        .await
        .unwrap();
    assert_eq!(res["children_deleted"].as_u64().unwrap(), 1);
    assert!(emb.get(&chunk2.koid).await.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
