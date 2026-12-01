//! The embedding model is the user's choice: any installed local model, or any
//! OpenAI-compatible / Ollama endpoint. These pin that the choice is honoured
//! and never silently replaced.

mod common;

use std::time::{Duration, Instant};

fn health_with(tag: &str, extra: &[&str]) -> String {
    let db = std::env::temp_dir().join(format!("aikoql-embchoice-{tag}-db-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&db);
    common::register_temp_path(&db);
    let log =
        std::env::temp_dir().join(format!("aikoql-embchoice-{tag}-{}.log", std::process::id()));
    common::register_temp_path(&log);
    let srv = common::spawn_server(&db, &log, &[], extra);
    let health = common::wait_health(srv.port, Instant::now() + Duration::from_secs(60));
    assert!(health.contains(" 200 "), "health: {health}");
    health
}

#[test]
fn an_http_embedding_endpoint_is_available_in_the_default_build() {
    // Ollama and OpenAI-compatible servers are how users run any model they like.
    let h = health_with(
        "http",
        &[
            "--embedding-provider",
            "http",
            "--embedding-base-url",
            "http://127.0.0.1:9",
            "--embedding-model",
            "any-model",
        ],
    );
    assert!(
        !h.contains("not compiled"),
        "the shipped binary must include the http provider: {h}"
    );
}

fn fake_installed_model(store: &std::path::Path, id: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let dir = store.join(id.rsplit('/').next().unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    let files = [
        ("config.json", r#"{"hidden_size":384}"#.as_bytes().to_vec()),
        ("tokenizer.json", b"{}".to_vec()),
        ("model.safetensors", b"fake-weights".to_vec()),
    ];
    let mut sums = serde_json::Map::new();
    for (name, bytes) in &files {
        std::fs::write(dir.join(name), bytes).unwrap();
        sums.insert(
            name.to_string(),
            serde_json::json!(format!("{:x}", Sha256::digest(bytes))),
        );
    }
    let manifest =
        serde_json::json!({"format": 1, "model_id": id, "embedding_dimension": 384, "files": sums});
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    dir
}

#[test]
fn serve_loads_the_local_model_the_user_chose_not_only_the_default() {
    let store = std::env::temp_dir().join(format!("aikoql-embchoice-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    common::register_temp_path(&store);
    fake_installed_model(&store, "someorg/my-model");
    let h = health_with(
        "local",
        &[
            "--model-dir",
            store.to_str().unwrap(),
            "--embedding-model",
            "someorg/my-model",
        ],
    );
    // The model IS installed: serve must try it (the fake weights cannot load, and
    // it must say so), not claim it is missing or quietly use the default.
    assert!(!h.contains("is not installed"), "it is installed: {h}");
    assert!(h.contains("my-model"), "names the model it tried: {h}");
}
