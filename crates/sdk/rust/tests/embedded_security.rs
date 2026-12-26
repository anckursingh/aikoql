use aikoql_sdk::{Embedded, EmbeddedCipher, RelationshipInput, RememberParams};
use serde_json::{json, Map};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "aikoql-emb-sec-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn dir_contains_bytes(dir: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if dir_contains_bytes(&p, needle) {
                return true;
            }
        } else if let Ok(data) = std::fs::read(&p) {
            if data.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        }
    }
    false
}

fn props(title: &str, text: &str) -> Map<String, serde_json::Value> {
    let mut m = Map::new();
    m.insert("title".into(), json!(title));
    m.insert("text".into(), json!(text));
    m
}

#[tokio::test]
async fn encrypted_embedded_writes_zero_plaintext_to_disk() {
    let dir = scratch_dir("no-plaintext");
    let path = dir.to_string_lossy().to_string();
    let key = [0x42u8; 32];
    let secret = "TOP_SECRET_QUANTUM_NOTE_987654321";

    let koid = {
        let db = Embedded::open_encrypted(&path, key, EmbeddedCipher::Aes256Gcm).unwrap();
        let rem = db
            .remember(RememberParams {
                type_name: "note".into(),
                properties: Some(props("Private Vault", secret)),
                tags: Some(vec!["private".into()]),
                ..RememberParams::default()
            })
            .await
            .unwrap();
        rem.koid
    };

    // Every byte stored on disk (WAL/SST/MANIFEST) must NOT contain the secret plaintext.
    assert!(
        !dir_contains_bytes(&dir, secret.as_bytes()),
        "plaintext secret leaked to disk inside encrypted aikoql-v2 store"
    );

    // Reopen with the exact same key and verify plaintext roundtrips cleanly.
    let db = Embedded::open_encrypted(&path, key, EmbeddedCipher::Aes256Gcm).unwrap();
    let got = db.get(&koid).await.unwrap();
    assert_eq!(got.properties["text"], json!(secret));
    assert_eq!(got.tags, vec!["private"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn encrypted_embedded_wrong_key_fails_closed() {
    let dir = scratch_dir("wrong-key");
    let path = dir.to_string_lossy().to_string();
    let good_key = [0x11u8; 32];
    let mut bad_key = good_key;
    bad_key[0] ^= 0x01; // single-bit flip

    let koid = {
        let db = Embedded::open_encrypted(&path, good_key, EmbeddedCipher::Aes256Gcm).unwrap();
        db.remember(RememberParams {
            type_name: "note".into(),
            properties: Some(props("Secret", "MUST_NOT_DECRYPT")),
            ..RememberParams::default()
        })
        .await
        .unwrap()
        .koid
    };

    // Either open_encrypted itself fails closed immediately, or get() fails closed — zero plaintext ever returned.
    match Embedded::open_encrypted(&path, bad_key, EmbeddedCipher::Aes256Gcm) {
        Err(_) => {}
        Ok(db) => {
            assert!(
                db.get(&koid).await.is_err(),
                "wrong key must never decrypt stored records"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn encrypted_embedded_chacha20_poly1305_and_graph_links_persist() {
    let dir = scratch_dir("chacha-graph");
    let path = dir.to_string_lossy().to_string();
    let key = [0x77u8; 32];

    let (target_koid, source_koid) = {
        let db = Embedded::open_encrypted(&path, key, EmbeddedCipher::ChaCha20Poly1305).unwrap();
        let target = db
            .remember(RememberParams {
                type_name: "note".into(),
                properties: Some(props("Architecture", "AikoQL embedded design")),
                tags: Some(vec!["architecture".into()]),
                ..RememberParams::default()
            })
            .await
            .unwrap();
        let source = db
            .remember(RememberParams {
                type_name: "note".into(),
                properties: Some(props("Daily", "See [[Architecture]]")),
                tags: Some(vec!["daily".into(), "architecture".into()]),
                relationships: Some(vec![RelationshipInput {
                    rel_type: "wikilink".into(),
                    target: target.koid.clone(),
                }]),
                ..RememberParams::default()
            })
            .await
            .unwrap();
        (target.koid, source.koid)
    };

    assert!(!dir_contains_bytes(&dir, b"AikoQL embedded design"));

    let db = Embedded::open_encrypted(&path, key, EmbeddedCipher::ChaCha20Poly1305).unwrap();
    let src = db.get(&source_koid).await.unwrap();
    assert_eq!(src.tags, vec!["daily", "architecture"]);
    assert_eq!(
        src.relationships,
        vec![RelationshipInput {
            rel_type: "wikilink".into(),
            target: target_koid,
        }]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn encrypted_embedded_legal_erase_survives_restart() {
    let dir = scratch_dir("erase");
    let path = dir.to_string_lossy().to_string();
    let key = [0x99u8; 32];

    let koid = {
        let db = Embedded::open_encrypted(&path, key, EmbeddedCipher::Aes256Gcm).unwrap();
        let rem = db
            .remember(RememberParams {
                type_name: "note".into(),
                properties: Some(props("Passport", "SENSITIVE_ID_12345")),
                ..RememberParams::default()
            })
            .await
            .unwrap();
        db.forget(&rem.koid, "erase").await.unwrap();
        rem.koid
    };

    let db = Embedded::open_encrypted(&path, key, EmbeddedCipher::Aes256Gcm).unwrap();
    assert!(
        db.get(&koid).await.is_err(),
        "erased note must not be readable after restart"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
