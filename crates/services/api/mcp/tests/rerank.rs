//! A cross-encoder re-scores the fused candidates of `memory_search` and `recall`, and an agent can see that it did.
//!
//! Needs the default embedding model and the cross-encoder (`aikoql model install` and
//! `aikoql model install cross-encoder/ms-marco-MiniLM-L-6-v2`) and skips without them, so it runs on a machine
//! that has both, not in CI.

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn store() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?)
        .join(".aikoql")
        .join("models");
    let has = |id: &str| {
        root.join(aikoql_semantic::provider::model_slug(id))
            .is_dir()
    };
    (has(aikoql_semantic::provider::DEFAULT_MODEL_ID)
        && has("cross-encoder/ms-marco-MiniLM-L-6-v2"))
    .then_some(root)
}

struct Server {
    child: Child,
    stdin: std::process::ChildStdin,
    out: BufReader<std::process::ChildStdout>,
    id: u64,
}

impl Server {
    fn start(db: &Path, memory: &Path, models: &Path, home: &Path, extra: &[&str]) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .args([
                "serve",
                db.to_str().unwrap(),
                "--model-dir",
                models.to_str().unwrap(),
            ])
            .args(["--memory-dir", memory.to_str().unwrap()])
            .args(extra)
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut s = Server {
            child,
            stdin,
            out,
            id: 0,
        };
        s.call(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
        );
        s
    }
    fn call(&mut self, method: &str, params: J) -> J {
        self.id += 1;
        let req = json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params});
        writeln!(self.stdin, "{req}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.out.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            if let Ok(f) = serde_json::from_str::<J>(line.trim()) {
                if f["id"] == self.id {
                    return f;
                }
            }
        }
    }
    fn tool(&mut self, name: &str, args: J) -> J {
        let f = self.call("tools/call", json!({"name": name, "arguments": args}));
        serde_json::from_str(f["result"]["content"][0]["text"].as_str().unwrap_or("{}"))
            .unwrap_or(J::Null)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const MEMORIES: [(&str, &str); 4] = [
    (
        "museums",
        "Berlin is a city in Germany with many museums, parks and galleries.",
    ),
    (
        "population",
        "The population of Berlin is about 3.7 million people.",
    ),
    ("beer", "Munich hosts a large beer festival every autumn."),
    (
        "olympics",
        "Berlin hosted the 1936 Summer Olympics at its stadium.",
    ),
];

fn run(extra: &[&str]) -> J {
    let store = store().unwrap();
    let root =
        std::env::temp_dir().join(format!("rerank-{}-{}", std::process::id(), extra.join("")));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mut s = Server::start(
        &root.join("db"),
        &root.join("memory"),
        &store,
        &root.join("home"),
        extra,
    );
    for (name, body) in MEMORIES {
        s.tool(
            "memory_store",
            json!({"name": name, "description": name, "content": body}),
        );
    }
    // right after a store the background embedder holds the model and a search falls back to keywords (reranked_by
    // is null then); wait for the semantic path, which is where the reranker applies
    let ask = |s: &mut Server| {
        s.tool(
            "memory_search",
            json!({"query": "How many people live in Berlin?", "max_results": 4, "wait_for_freshness_ms": 20000}),
        )
    };
    let mut r = ask(&mut s);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while r["reranked_by"].is_null() && extra.is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(500));
        r = ask(&mut s);
    }
    let _ = std::fs::remove_dir_all(&root);
    r
}

#[test]
fn memory_search_is_reranked_by_the_installed_cross_encoder() {
    if store().is_none() {
        eprintln!("[SKIP] the embedding model and the cross-encoder are not both installed");
        return;
    }
    let r = run(&[]);
    assert!(
        r["reranked_by"]
            .as_str()
            .is_some_and(|m| m.contains("ms-marco")),
        "the answer says which model reranked it: {r}"
    );
    assert_eq!(
        r["semantic"],
        json!(true),
        "the answer says the semantic leg ran: {r}"
    );
    let first = r["results"][0]["snippet"].as_str().unwrap_or_default();
    assert!(
        first.contains("3.7 million"),
        "the passage that answers the question is first: {r}"
    );
}

#[test]
fn rerank_model_none_turns_it_off_and_search_still_works() {
    if store().is_none() {
        eprintln!("[SKIP] the embedding model and the cross-encoder are not both installed");
        return;
    }
    let r = run(&["--rerank-model", "none"]);
    assert!(r["reranked_by"].is_null(), "{r}");
    assert!(
        r["semantic"].is_boolean(),
        "memory_search always says whether the semantic leg ran: {r}"
    );
    assert!(r["count"].as_u64().unwrap_or(0) >= 1, "{r}");
}

#[test]
fn a_named_rerank_model_that_is_not_installed_stops_the_server_with_the_fix() {
    let Some(store) = store() else {
        return;
    };
    // a fresh directory each run: the server creates it before it checks the model, and a leftover one is "not a database"
    let db = std::env::temp_dir().join(format!("rerank-bad-db-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&db);
    let out = Command::new(env!("CARGO_BIN_EXE_aikoql"))
        .args(["serve", db.to_str().unwrap()])
        .args([
            "--model-dir",
            store.to_str().unwrap(),
            "--rerank-model",
            "someone/not-installed",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&db);
    let _ = std::fs::remove_file(db.with_extension("server.log"));
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("model install someone/not-installed"), "{err}");
}
