//! Changing the embedding model on an existing database must re-embed, never mix.
//! The server files each model's vectors under the model's own name, recall searches only the
//! running model's, and the semantic engine re-embeds an entry made by another model. If the
//! scoping stayed and the re-embedding broke, recall after a switch would find nothing.
//!
//! Needs the local default embedding model (`aikoql model install`) and skips without it, so it
//! runs on a machine that has one, not in CI. A second store holds the same weights under another
//! manifest id: identical weights cannot show that old and new vectors would have mixed, but they
//! pin the whole switch path.

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn default_store() -> Option<PathBuf> {
    let root = match std::env::var("AIKOQL_TEST_MODEL_DIR") {
        Ok(d) => PathBuf::from(d),
        Err(_) => {
            PathBuf::from(std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?)
                .join(".aikoql")
                .join("models")
        }
    };
    root.join(aikoql_semantic::provider::model_slug(
        aikoql_semantic::provider::DEFAULT_MODEL_ID,
    ))
    .is_dir()
    .then_some(root)
}

/// The default model's files under another model id, in a store of its own.
fn sibling_store(default: &Path, into: &Path) {
    let slug = aikoql_semantic::provider::model_slug(aikoql_semantic::provider::DEFAULT_MODEL_ID);
    let from = default.join(slug);
    let to = into.join(slug);
    std::fs::create_dir_all(&to).unwrap();
    for f in ["config.json", "tokenizer.json", "model.safetensors"] {
        std::fs::copy(from.join(f), to.join(f)).unwrap();
    }
    let mut m: J =
        serde_json::from_str(&std::fs::read_to_string(from.join("manifest.json")).unwrap())
            .unwrap();
    m["model_id"] = json!("test/sibling-copy-of-the-default");
    std::fs::write(to.join("manifest.json"), m.to_string()).unwrap();
}

struct Server {
    child: Child,
    stdin: std::process::ChildStdin,
    out: BufReader<std::process::ChildStdout>,
    id: u64,
}

impl Server {
    fn start(db: &Path, memory: &Path, models: &Path, home: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .args([
                "serve",
                db.to_str().unwrap(),
                "--model-dir",
                models.to_str().unwrap(),
            ])
            .args(["--memory-dir", memory.to_str().unwrap()])
            // this test is about the embedder alone: a machine with the full default install (reranker and entity tagger too) would otherwise get
            // them switched on, and the reranker changes which memories a paraphrase finds
            .args(["--rerank-model", "none", "--entity-model", "none"])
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

const FACTS: [(&str, &str); 4] = [
    ("deploy", "Releases roll out to a small share of traffic first and are widened only when error rates stay flat."),
    ("invoice", "Customer invoices are generated on the first day of each month and emailed as PDF."),
    ("theme", "Alice prefers dark mode and a large monospace font in her editor."),
    ("backup", "Nightly encrypted backups are copied to a second region and kept for thirty days."),
];
// no content word in common with the fact each one is about
const QUERIES: [(&str, &str); 4] = [
    ("gradual canary delivery of software updates", "deploy"),
    ("bills dispatched to clients periodically", "invoice"),
    ("interface colour scheme choice for a coworker", "theme"),
    ("disaster recovery redundancy offsite", "backup"),
];

fn found_first(s: &mut Server) -> usize {
    QUERIES
        .iter()
        .filter(|(q, want)| {
            let r = s.tool("recall", json!({"query": q, "k": 3}));
            let top = r["items"][0].to_string().to_lowercase();
            top.contains(want)
        })
        .count()
}

fn wait_for_hits(s: &mut Server) -> usize {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut hits = found_first(s);
    while hits < 3 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_secs(2));
        hits = found_first(s);
    }
    hits
}

#[test]
fn switching_the_embedding_model_re_embeds_instead_of_mixing() {
    let Some(store) = default_store() else {
        eprintln!("[SKIP] no local embedding model (run `aikoql model install`)");
        return;
    };
    let root = std::env::temp_dir().join(format!("modelswitch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let (db, memory, home) = (root.join("db"), root.join("memory"), root.join("home"));
    let other = root.join("other-store");
    sibling_store(&store, &other);

    {
        let mut a = Server::start(&db, &memory, &store, &home);
        for (name, body) in FACTS {
            a.tool(
                "memory_store",
                json!({"name": name, "description": body, "content": body}),
            );
        }
        let hits = wait_for_hits(&mut a);
        assert!(
            hits >= 3,
            "premise: the default model finds them ({hits}/4)"
        );
    }
    // the same database, now served by a model with another identity
    let mut b = Server::start(&db, &memory, &other, &home);
    // The re-embedding runs in the background, so poll until it has had time: what matters is
    // that it happens (old vectors are not left unreachable), not how fast on a busy machine.
    let hits = wait_for_hits(&mut b);
    assert!(
        hits >= 3,
        "after a model switch recall must come to find them ({hits}/4): old vectors are re-embedded, not left unreachable"
    );
    drop(b);
    let _ = std::fs::remove_dir_all(root);
}
