//! AG-11 — memory scopes, enforced where reads are enforced (the kernel):
//! `private` (default) — only the writer; `shared` — everyone in the
//! writer's tenant (an ACL entry for all principals, inside tenant
//! confinement); `session` — the writer, from the same session (run_id)
//! only. Promotion is `memory_update {scope}`: a new version, never a
//! silent ACL edit. Only the owner writes a memory.

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("memscope-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

// shortcut: another copy of the private stdio client (debt ledger:
// connectors/mod.rs:457), extract a shared one when a seventh appears
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Mcp {
    fn serve(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .arg("serve")
            .arg(root.join("db"))
            .env("AIKOQL_MEMORY_DIR", root.join("memory"))
            .env("HOME", root.join("home"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn aikoql serve");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut m = Mcp {
            child,
            stdin,
            stdout,
            next: 0,
        };
        m.call(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
        );
        m
    }

    fn call(&mut self, method: &str, params: J) -> J {
        self.next += 1;
        let id = self.next;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            if let Ok(frame) = serde_json::from_str::<J>(line.trim()) {
                if frame["id"].as_u64() == Some(id) {
                    return frame;
                }
            }
        }
    }

    /// A tool call as `who` (stdio trusts the caller's subject + tenant).
    fn tool(&mut self, who: &str, tenant: &str, name: &str, args: J) -> J {
        let mut args = args;
        args["subject"] = json!(who);
        args["tenant"] = json!(tenant);
        let r = self.call("tools/call", json!({"name": name, "arguments": args}));
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {r}"));
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    }

    fn store(
        &mut self,
        who: &str,
        tenant: &str,
        name: &str,
        content: &str,
        scope: Option<&str>,
    ) -> J {
        let mut args = json!({"name": name, "description": name, "content": content});
        // AG-33: these tests are about scopes — store as user content so
        // the names come back unfenced
        args["trust"] = json!("user");
        if let Some(s) = scope {
            args["scope"] = json!(s);
        }
        self.tool(who, tenant, "memory_store", args)
    }

    fn search(&mut self, who: &str, tenant: &str, query: &str) -> Vec<String> {
        let r = self.tool(who, tenant, "memory_search", json!({"query": query}));
        r["results"]
            .as_array()
            .unwrap_or_else(|| panic!("memory_search: {r}"))
            .iter()
            .map(|x| x["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn recalls(&mut self, who: &str, tenant: &str, query: &str) -> Vec<String> {
        let r = self.tool(
            who,
            tenant,
            "recall",
            json!({"query": query, "wait_for_freshness_ms": 5000}),
        );
        r["items"]
            .as_array()
            .unwrap_or_else(|| panic!("recall: {r}"))
            .iter()
            .map(|x| x["koid"].as_str().unwrap().to_string())
            .collect()
    }

    fn session(&mut self, run: &str) {
        let r = self.call(
            "tools/call",
            json!({"name": "session_init", "arguments": {"run_id": run}}),
        );
        assert!(r.get("error").is_none(), "session_init: {r}");
    }
}

#[test]
fn s01_a_private_memory_reaches_no_one_else_by_any_read() {
    let root = tmp("private");
    let mut m = Mcp::serve(&root);
    let koid = m.store(
        "alice",
        "acme",
        "alice-pin",
        "alice's locker code is 4417",
        None,
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        m.search("alice", "acme", "locker code"),
        vec!["alice-pin"],
        "the writer finds it"
    );
    assert!(
        m.search("bob", "acme", "locker code").is_empty(),
        "memory_search"
    );
    assert!(
        !m.recalls("bob", "acme", "locker code").contains(&koid),
        "recall"
    );
    let got = m.tool("bob", "acme", "get", json!({"koid": koid}));
    assert!(!got.to_string().contains("4417"), "get: {got}");
    let q = m.tool(
        "bob",
        "acme",
        "aikoql",
        json!({"query": "MATCH Memory RETURN content"}),
    );
    assert!(!q.to_string().contains("4417"), "aikoql: {q}");
}

#[test]
fn s02_a_shared_memory_is_readable_by_the_tenant_but_not_writable() {
    let root = tmp("shared");
    let mut m = Mcp::serve(&root);
    let stored = m.store(
        "alice",
        "acme",
        "wifi",
        "the office wifi password is tulip-42",
        Some("shared"),
    );
    assert_eq!(stored["scope"], json!("shared"), "{stored}");
    assert_eq!(
        m.search("bob", "acme", "wifi password"),
        vec!["wifi"],
        "bob reads a shared memory"
    );
    assert!(
        !m.recalls("bob", "acme", "wifi password").is_empty(),
        "recall too"
    );
    let u = m.tool(
        "bob",
        "acme",
        "memory_update",
        json!({"name": "wifi", "content": "hijacked"}),
    );
    assert!(
        u.to_string().contains("error") || u.to_string().contains("not"),
        "bob cannot edit it: {u}"
    );
    let r = m.tool(
        "alice",
        "acme",
        "memory_search",
        json!({"query": "wifi password"}),
    );
    assert!(
        r["results"][0]["snippet"]
            .as_str()
            .is_some_and(|s| s.contains("tulip-42")),
        "unchanged: {r}"
    );
}

#[test]
fn s03_sharing_stops_at_the_tenant() {
    let root = tmp("tenant");
    let mut m = Mcp::serve(&root);
    m.store(
        "alice",
        "acme",
        "roadmap",
        "acme ships the new dashboard in May",
        Some("shared"),
    );
    assert!(
        m.search("carol", "globex", "dashboard").is_empty(),
        "another tenant never sees it"
    );
    // AG-33: undeclared memories come back fenced, the name inside its fence
    let hits = m.search("bob", "acme", "dashboard");
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert!(hits[0].contains("roadmap"), "{hits:?}");
}

#[test]
fn s04_a_session_memory_stays_in_its_session() {
    let root = tmp("session");
    let mut m = Mcp::serve(&root);
    m.session("run-1");
    let stored = m.store(
        "alice",
        "acme",
        "scratch",
        "draft numbers for the q3 forecast",
        Some("session"),
    );
    assert_eq!(
        m.search("alice", "acme", "q3 forecast"),
        vec!["scratch"],
        "its own session"
    );
    let external = root.join("external");
    let external_owner = external.join("tenants/t-acme/owners/t-alice");
    std::fs::create_dir_all(&external_owner).unwrap();
    let mirror = Path::new(stored["path"].as_str().unwrap());
    let outdated = std::fs::read_to_string(mirror)
        .unwrap()
        .replace("draft numbers", "outdated numbers");
    let windows_copy = format!("\u{feff}{}", outdated.replace('\n', "\r\n"));
    std::fs::write(external_owner.join("scratch.md"), windows_copy).unwrap();
    std::fs::write(
        external_owner.join("manual.md"),
        "A handwritten migration checklist.",
    )
    .unwrap();
    let manual = m.tool(
        "alice",
        "acme",
        "memory_search",
        json!({"query": "migration checklist", "memory_dir": external}),
    );
    assert_eq!(manual["count"], 1, "{manual}");
    assert!(
        manual
            .to_string()
            .contains("handwritten migration checklist"),
        "{manual}"
    );
    let directories = [root.join("memory"), external];
    let head = json!({"koid": stored["koid"]});
    let exact = json!({"koid": stored["koid"], "version": 1});
    for request in [&head, &exact] {
        let own = m.tool("alice", "acme", "get", request.clone());
        assert_eq!(own["version"], 1, "{own}");
    }
    m.session("run-2");
    assert!(
        m.search("alice", "acme", "q3 forecast").is_empty(),
        "another session of the same writer"
    );
    for directory in &directories {
        let files = m.tool(
            "alice",
            "acme",
            "memory_search",
            json!({"query": "q3 forecast", "memory_dir": directory}),
        );
        assert_eq!(files["count"], 0, "{files}");
    }
    for request in [&head, &exact] {
        let other_run = m.tool("alice", "acme", "get", request.clone());
        assert!(other_run.to_string().contains("not found"), "{other_run}");
    }
    for (tool, args) in [
        (
            "memory_store",
            json!({"name":"scratch","description":"replacement","content":"new"}),
        ),
        ("memory_update", json!({"name":"scratch","scope":"shared"})),
        ("memory_delete", json!({"name":"scratch"})),
    ] {
        let refused = m.tool("alice", "acme", tool, args);
        assert!(
            refused.to_string().contains("not found"),
            "{tool}: {refused}"
        );
    }
    m.session("run-1");
    assert_eq!(
        m.search("alice", "acme", "q3 forecast"),
        vec!["scratch"],
        "back in run-1"
    );
    for directory in &directories {
        let files = m.tool(
            "alice",
            "acme",
            "memory_search",
            json!({"query": "q3 forecast", "memory_dir": directory}),
        );
        assert_eq!(files["count"], 1, "{files}");
        assert!(files.to_string().contains("draft numbers"), "{files}");
    }
    assert!(
        m.search("bob", "acme", "q3 forecast").is_empty(),
        "never another principal"
    );
    let shared = m.tool(
        "alice",
        "acme",
        "memory_update",
        json!({
            "name": "scratch", "scope": "shared", "content": "published forecast"
        }),
    );
    assert_eq!(shared["version"], 2, "{shared}");
    let cited = json!({"koid": stored["koid"], "version": 1});
    let own = m.tool("alice", "acme", "get", cited.clone());
    assert_eq!(own["version"], 1, "{own}");
    m.session("run-2");
    let other_run = m.tool("alice", "acme", "get", cited);
    assert!(other_run.to_string().contains("not found"), "{other_run}");
}

#[test]
fn s05_promotion_is_a_new_version() {
    let root = tmp("promote");
    let mut m = Mcp::serve(&root);
    let koid = m.store(
        "alice",
        "acme",
        "oncall",
        "the escalation number is 555-0100",
        None,
    )["koid"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(m.search("bob", "acme", "escalation number").is_empty());
    let u = m.tool(
        "alice",
        "acme",
        "memory_update",
        json!({"name": "oncall", "scope": "shared"}),
    );
    assert_eq!(u["koid"], json!(koid), "{u}");
    assert_eq!(u["version"], json!(2), "{u}");
    assert_eq!(u["scope"], json!("shared"));
    assert_eq!(
        m.search("bob", "acme", "escalation number"),
        vec!["oncall"],
        "promoted"
    );
    let historical = json!({"koid": koid, "version": 1});
    let own = m.tool("alice", "acme", "get", historical.clone());
    assert_eq!(own["version"], 1, "{own}");
    let other = m.tool("bob", "acme", "get", historical);
    assert!(other.to_string().contains("not found"), "{other}");
}

/// MEM-TENANT — an agent's key/value memory belongs to the tenant it was
/// written in. `agent_memory` wrote it tenantless, so the writer's own
/// tenant-scoped read filtered it out (found by the C1 certification
/// harness: CHAT-MEM-005 read back `count: 0` right after the write), and
/// the idempotency key carried no tenant — another tenant writing the same
/// agent and key got the first tenant's object back.
#[test]
fn s06_an_agent_memory_is_read_back_in_its_tenant_and_only_there() {
    let root = tmp("agentmem");
    let mut m = Mcp::serve(&root);
    let w = m.tool(
        "assistant-1",
        "acme",
        "agent_memory",
        json!({"agent_id": "assistant-1", "key": "env", "value": "AWS", "ttl": 3600}),
    );
    let acme_koid = w["koid"]
        .as_str()
        .unwrap_or_else(|| panic!("{w}"))
        .to_string();
    let read = m.tool(
        "assistant-1",
        "acme",
        "agent_memory",
        json!({"agent_id": "assistant-1"}),
    );
    assert_eq!(read["count"], 1, "the writer reads its memory back: {read}");
    assert_eq!(read["memories"][0]["value"], "AWS", "{read}");

    let other = m.tool(
        "assistant-1",
        "globex",
        "agent_memory",
        json!({"agent_id": "assistant-1", "key": "env", "value": "GCP", "ttl": 3600}),
    );
    assert_ne!(
        other["koid"].as_str(),
        Some(acme_koid.as_str()),
        "another tenant's write is its own object: {other}"
    );
    let globex = m.tool(
        "assistant-1",
        "globex",
        "agent_memory",
        json!({"agent_id": "assistant-1"}),
    );
    assert_eq!(globex["count"], 1, "{globex}");
    assert_eq!(
        globex["memories"][0]["value"], "GCP",
        "never acme's: {globex}"
    );
}

/// MEM-SECRET beyond recall (Codex review of #49): a stored credential is
/// handed back raw by the direct read paths — `get` on a Memory and
/// `agent_memory` — though `recall` and `memory_search` mask it. A credential
/// (key, token, password, connection string) is masked on every read of a
/// memory object; personal data (email, SSN, card) is a separate policy and
/// is not touched here.
#[test]
fn s07_a_stored_credential_is_masked_on_every_read_of_a_memory() {
    let root = tmp("secretreads");
    let mut m = Mcp::serve(&root);
    let key = "AKIAIOSFODNN7EXAMPLE";
    let stored = m.store(
        "alice",
        "acme",
        "deploy-notes",
        &format!("the deploy key is {key} and the contact is dana@example.com"),
        None,
    );
    let koid = stored["koid"]
        .as_str()
        .unwrap_or_else(|| panic!("{stored}"))
        .to_string();

    let got = m.tool("alice", "acme", "get", json!({"koid": koid}));
    let raw = got.to_string();
    assert!(!raw.contains(key), "get returned the credential raw: {raw}");
    assert!(
        raw.contains("[REDACTED:AWS_KEY]"),
        "get masks it in place: {raw}"
    );
    assert!(
        raw.contains("dana@example.com"),
        "personal data is a separate policy, not masked by get: {raw}"
    );

    m.tool(
        "alice",
        "acme",
        "agent_memory",
        json!({"key": "aws", "value": format!("use {key} for staging"), "ttl": 3600}),
    );
    let read = m.tool("alice", "acme", "agent_memory", json!({}));
    let raw = read.to_string();
    assert!(
        !raw.contains(key) && raw.contains("[REDACTED:AWS_KEY]"),
        "agent_memory returned the credential raw: {raw}"
    );
}

/// MEM-TTL semantics (advisor review of #49): writing an `agent_memory` key
/// again is an UPDATE — the new value replaces the old, there is still one
/// memory under that key, and the TTL runs from this write. A rewrite used to
/// be swallowed as an idempotent replay: `stored: true`, the old value kept.
#[test]
fn s08_rewriting_an_agent_memory_key_updates_it_and_restarts_its_ttl() {
    let root = tmp("agentttl");
    let mut m = Mcp::serve(&root);
    let first = m.tool(
        "assistant-2",
        "acme",
        "agent_memory",
        json!({"key": "mood", "value": "calm", "ttl": 3}),
    );
    assert_eq!(first["stored"], true, "{first}");
    std::thread::sleep(std::time::Duration::from_millis(2200));
    // 2.2 s in: the first write is about to expire; rewrite the key
    let second = m.tool(
        "assistant-2",
        "acme",
        "agent_memory",
        json!({"key": "mood", "value": "tense", "ttl": 3}),
    );
    assert_eq!(second["stored"], true, "{second}");
    assert_eq!(
        second["koid"], first["koid"],
        "one object per key, not a second one: {first} {second}"
    );
    std::thread::sleep(std::time::Duration::from_millis(1500));
    // 3.7 s after the first write (past its TTL), 1.5 s after the rewrite
    let read = m.tool("assistant-2", "acme", "agent_memory", json!({}));
    assert_eq!(read["count"], 1, "the rewrite keeps the key alive: {read}");
    assert_eq!(
        read["memories"][0]["value"], "tense",
        "the new value replaced the old: {read}"
    );
}

#[test]
fn s_workstream_store_refuses_an_implicit_move() {
    let root = tmp("workstream-store");
    let mut m = Mcp::serve(&root);
    let mut note = json!({"name": "deployment", "description": "release deployment", "content": "kernel runbook", "workstream": "kernel", "trust": "user"});
    let first = m.tool("admin", "release", "memory_store", note.clone());
    assert_eq!(first["version"], 1, "{first}");
    let file = std::fs::read_to_string(first["path"].as_str().unwrap()).unwrap();
    note["workstream"] = json!("studio");
    note["content"] = json!("studio runbook");
    let refused = m.tool("admin", "release", "memory_store", note.clone());
    assert!(refused.to_string().contains("memory_update"), "{refused}");
    let current = m.tool("admin", "release", "get", json!({"koid": first["koid"]}));
    assert_eq!(current["version"], 1, "{current}");
    assert_eq!(current["properties"]["workstream"], "kernel", "{current}");
    assert_eq!(
        std::fs::read_to_string(first["path"].as_str().unwrap()).unwrap(),
        file
    );

    let moved = m.tool(
        "admin",
        "release",
        "memory_update",
        json!({"name": "deployment", "workstream": "studio"}),
    );
    assert_eq!(moved["version"], 2, "{moved}");
    note.as_object_mut().unwrap().remove("workstream");
    let stored = m.tool("admin", "release", "memory_store", note);
    assert_eq!(stored["koid"], first["koid"], "{stored}");
    let current = m.tool("admin", "release", "get", json!({"koid": first["koid"]}));
    assert_eq!(current["properties"]["workstream"], "studio", "{current}");
    assert_eq!(
        current["properties"]["content"], "studio runbook",
        "{current}"
    );
    drop(m);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn same_tenant_owners_have_independent_memory_files_and_indexes() {
    let root = tmp("owner-files");
    let mut m = Mcp::serve(&root);
    let alice = m.store(
        "alice",
        "acme",
        "deployment",
        "Alice's original checklist.",
        None,
    );
    let bob = m.store(
        "bob",
        "acme",
        "deployment",
        "Bob's original checklist.",
        None,
    );
    let alice_path = Path::new(alice["path"].as_str().unwrap());
    let bob_path = Path::new(bob["path"].as_str().unwrap());
    assert_ne!(alice_path.parent(), bob_path.parent());
    assert_ne!(alice["koid"], bob["koid"]);
    let update = m.tool(
        "alice",
        "acme",
        "memory_update",
        json!({
            "name": "deployment", "content": "Alice's revised checklist."
        }),
    );
    assert_eq!(update["path"], alice["path"], "{update}");
    assert!(std::fs::read_to_string(alice_path)
        .unwrap()
        .contains("Alice's revised"));
    assert!(std::fs::read_to_string(bob_path)
        .unwrap()
        .contains("Bob's original"));
    let file_search = m.tool(
        "alice",
        "acme",
        "memory_search",
        json!({
            "query": "deployment", "memory_dir": root.join("memory")
        }),
    );
    assert_eq!(file_search["count"], 1, "{file_search}");
    assert!(
        file_search.to_string().contains("Alice's revised"),
        "{file_search}"
    );
    let removed = m.tool(
        "alice",
        "acme",
        "memory_delete",
        json!({"name":"deployment"}),
    );
    assert_eq!(removed["deleted"], true, "{removed}");
    assert!(!alice_path.exists());
    assert!(bob_path.exists());
    let bob_index = bob_path.with_file_name("MEMORY.md");
    assert!(std::fs::read_to_string(&bob_index)
        .unwrap()
        .contains("deployment.md"));
    let alice_remaining = m.store(
        "alice",
        "acme",
        "deployment",
        "Alice's retained deployment notes.",
        None,
    );
    let alice_remaining_path = Path::new(alice_remaining["path"].as_str().unwrap());
    let old_bob = root.join("memory/tenants/t-acme/deployment.md");
    std::fs::copy(bob_path, &old_bob).unwrap();
    let erase = m.tool(
        "operator",
        "acme",
        "forget",
        json!({
            "roles": ["admin"], "koid": bob["koid"], "mode": "erase"
        }),
    );
    assert_eq!(erase["koid"], bob["koid"], "{erase}");
    assert!(!bob_path.exists());
    assert!(
        !old_bob.exists(),
        "an attributable old copy is erased as well"
    );
    assert!(std::fs::read_to_string(alice_remaining_path)
        .unwrap()
        .contains("Alice's retained"));
    assert!(
        std::fs::read_to_string(alice_remaining_path.with_file_name("MEMORY.md"))
            .unwrap()
            .contains("](deployment.md)")
    );

    assert!(!std::fs::read_to_string(bob_index)
        .unwrap()
        .contains("deployment.md"));
    drop(m);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn restart_migrates_an_unambiguous_legacy_tenant_file_and_preserves_ambiguous_files() {
    let root = tmp("legacy-owner-files");
    let tenant = root.join("memory/tenants/t-acme");
    let mut m = Mcp::serve(&root);
    let clean = m.store("alice", "acme", "handoff", "Only one author.", None);
    let uncertain = m.store("alice", "acme", "plan", "A shared checklist.", None);
    let bob = m.store("bob", "acme", "plan", "A shared checklist.", None);
    let clean_path = PathBuf::from(clean["path"].as_str().unwrap());
    let flat_clean = tenant.join("handoff.md");
    let flat_uncertain = tenant.join("plan.md");
    if clean_path != flat_clean {
        std::fs::rename(&clean_path, &flat_clean).unwrap();
        let raw = std::fs::read_to_string(bob["path"].as_str().unwrap()).unwrap();
        let unmarked = raw
            .lines()
            .filter(|line| !line.contains("mirror_koid:"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&flat_uncertain, unmarked).unwrap();
    }
    drop(m);
    let mut m = Mcp::serve(&root);
    let reread = m.tool("alice", "acme", "get", json!({"koid":clean["koid"]}));
    assert_eq!(reread["version"], 1, "{reread}");
    assert!(!flat_clean.exists());
    assert!(clean_path.exists());
    assert!(
        flat_uncertain.exists(),
        "an ambiguous flat file must stay in place"
    );
    let alice_state = m.tool("alice", "acme", "get", json!({"koid":uncertain["koid"]}));
    assert_eq!(alice_state["properties"]["content"], "A shared checklist.");
    let bob_state = m.tool("bob", "acme", "get", json!({"koid":bob["koid"]}));
    assert_eq!(bob_state["properties"]["content"], "A shared checklist.");
    drop(m);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn legacy_migration_verifies_owner_projection_before_retiring_source() {
    let root = tmp("legacy-interrupted");
    let tenant = root.join("memory/tenants/t-acme");
    let mut m = Mcp::serve(&root);
    let mut cases = Vec::new();
    for name in ["empty", "wrong-id", "stale", "unindexed"] {
        let store = m.store("alice", "acme", name, "Original approved content.", None);
        let file = PathBuf::from(store["path"].as_str().unwrap());
        let source = tenant.join(format!("{name}.md"));
        let original = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&source, &original).unwrap();
        let destination = match name {
            "empty" => String::new(),
            "wrong-id" => original.replace(store["koid"].as_str().unwrap(), "another-record"),
            "stale" => original.replace("Original approved content.", "Earlier content."),
            _ => original.clone(),
        };
        std::fs::write(&file, &destination).unwrap();
        cases.push((name, file, source, original, destination));
    }
    let index = cases[0].1.with_file_name("MEMORY.md");
    std::fs::write(
        &index,
        "- [Backup](backup.md) — mentions unindexed.md
",
    )
    .unwrap();
    drop(m);

    for _ in 0..2 {
        let m = Mcp::serve(&root);
        let current_index = std::fs::read_to_string(&index).unwrap();
        for (name, file, source, original, destination) in &cases {
            let actual = std::fs::read_to_string(file).unwrap();
            if matches!(*name, "empty" | "wrong-id") {
                assert_eq!(std::fs::read_to_string(source).unwrap(), *original);
                assert_eq!(actual, *destination);
                assert!(!current_index.contains(&format!("]({name}.md)")));
            } else {
                assert!(!source.exists(), "legacy source retained for {name}");
                assert!(actual.contains("Original approved content."));
                assert_eq!(current_index.matches(&format!("]({name}.md)")).count(), 1);
            }
        }
        drop(m);
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn startup_rebuilds_managed_owner_projection_from_the_committed_head() {
    let root = tmp("projection-reconcile");
    let mut m = Mcp::serve(&root);
    let reserved = m.tool(
        "alice", "acme", "remember",
        json!({"type_name":"Memory", "properties":{"name":"raw"}, "extensions":{"_aikoql_managed_projection":true}}),
    );
    assert!(
        reserved.to_string().contains("is kernel-managed"),
        "{reserved}"
    );
    let note = m.tool(
        "alice", "acme", "memory_store",
        json!({"name":"handoff","description":"handoff","content":"Initial decision text.","memory_dir":root.join("memory").join(".")}),
    );
    assert!(note["koid"].is_string(), "{note}");
    let current = m.tool(
        "alice",
        "acme",
        "memory_update",
        json!({"name":"handoff","content":"Committed decision revision."}),
    );
    assert_eq!(current["version"], 2, "{current}");
    let file = PathBuf::from(current["path"].as_str().unwrap());
    let index = file.with_file_name("MEMORY.md");
    let rename = m.tool(
        "alice",
        "acme",
        "remember",
        json!({"koid":note["koid"],"type_name":"Memory","properties":{"name":"new-name"}}),
    );
    assert!(
        rename
            .to_string()
            .contains("managed memory identity is immutable"),
        "{rename}"
    );
    assert!(!file.with_file_name("new-name.md").exists());
    drop(m);
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_file(&index).unwrap();

    let mut m = Mcp::serve(&root);
    let restored = std::fs::read_to_string(&file).unwrap();
    assert!(
        restored.contains("Committed decision revision."),
        "{restored}"
    );
    assert!(
        restored.contains(note["koid"].as_str().unwrap()),
        "{restored}"
    );
    assert_eq!(
        std::fs::read_to_string(&index)
            .unwrap()
            .matches("](handoff.md)")
            .count(),
        1
    );
    let erased = m.tool(
        "alice",
        "acme",
        "forget",
        json!({
            "roles":["admin"], "koid":note["koid"],"mode":"erase"
        }),
    );
    assert_eq!(erased["koid"], note["koid"], "{erased}");
    drop(m);
    let m = Mcp::serve(&root);
    assert!(!file.exists());
    drop(m);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn managed_projection_recovers_committed_deletions_across_restarts() {
    use aikoql_kernel::{ForgetMode, Kernel, RememberRequest, Subject, SystemClock, Value, KOID};
    use std::sync::Arc;

    let root = tmp("projection-delete-restart");
    let mut m = Mcp::serve(&root);
    let mut cases = Vec::new();
    for (name, mode) in [
        ("before-unlink", ForgetMode::Tombstone),
        ("after-unlink", ForgetMode::Tombstone),
        ("hard-erase", ForgetMode::Erase),
        ("replacement", ForgetMode::Erase),
    ] {
        let note = if name == "after-unlink" {
            m.tool(
                "alice",
                "acme",
                "memory_store",
                json!({
                    "name": name,
                    "description": "First line\nOld continuation",
                    "content": "Old managed memory",
                }),
            )
        } else {
            m.store("alice", "acme", name, "Old managed memory", None)
        };
        let id = KOID::from_hex(note["koid"].as_str().unwrap()).unwrap();
        let path = PathBuf::from(note["path"].as_str().unwrap());
        cases.push((name, mode, id, path));
    }
    let untouched = m.store("bob", "acme", "hard-erase", "Other owner's memory", None);
    let untouched = PathBuf::from(untouched["path"].as_str().unwrap());
    drop(m);

    let index = cases[0].3.with_file_name("MEMORY.md");
    let original_index = std::fs::read_to_string(&index).unwrap().replace(
        "First line Old continuation",
        "First line\nOld continuation",
    );
    assert!(original_index.contains("First line\nOld continuation"));
    let kernel = Kernel::open(
        Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(root.join("db")).unwrap()),
        Arc::new(SystemClock),
        7,
    )
    .unwrap();
    let alice = Subject::new("alice").in_tenant("acme");
    let admin = Subject::with_roles("root", &["admin"]);
    for (name, mode, id, path) in &cases {
        let metadata = kernel.get(alice.clone(), id).unwrap().metadata;
        // Commit without the MCP filesystem callback, as if interrupted immediately after commit.
        kernel.forget(admin.clone(), id, *mode, None, None).unwrap();
        match *name {
            "after-unlink" => std::fs::remove_file(path).unwrap(),
            "replacement" => {
                let mut request = RememberRequest::create(alice.clone(), metadata);
                request
                    .properties
                    .insert("name".into(), Value::Text((*name).into()));
                let replacement = kernel.remember(request).unwrap().koid.to_hex();
                let file = std::fs::read_to_string(path).unwrap();
                std::fs::write(
                    path,
                    file.replace(&id.to_hex(), &replacement)
                        .replace("Old managed memory", "Replacement memory"),
                )
                .unwrap();
            }
            "hard-erase" => {
                let flat = root.join("memory/tenants/t-acme/hard-erase.md");
                std::fs::copy(path, flat).unwrap();
            }
            _ => {}
        }
    }
    std::fs::write(&index, format!("{original_index}Keep this note.\n")).unwrap();
    assert!(kernel.memory_projection_erase_pending().unwrap());
    drop(kernel);

    for _ in 0..2 {
        let m = Mcp::serve(&root);
        let entries = std::fs::read_to_string(&index).unwrap();
        assert!(!entries.contains("Old continuation"), "{entries}");
        for (name, _, _, path) in &cases[..3] {
            assert!(!path.exists(), "{name} left a managed projection");
            assert!(!entries.contains(&format!("]({name}.md)")), "{entries}");
        }
        assert!(!root.join("memory/tenants/t-acme/hard-erase.md").exists());
        assert!(entries.contains("](replacement.md)") && entries.contains("Keep this note."));
        assert!(std::fs::read_to_string(&cases[3].3)
            .unwrap()
            .contains("Replacement memory"));
        assert!(std::fs::read_to_string(&untouched)
            .unwrap()
            .contains("Other owner's memory"));
        drop(m);
    }

    let mut m = Mcp::serve(&root);
    let reused = m.store("alice", "acme", "before-unlink", "New memory", None);
    assert!(reused["koid"].is_string(), "{reused}");
    assert_ne!(reused["koid"], cases[0].2.to_hex());
    drop(m);
    let reopened = Kernel::open(
        Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(root.join("db")).unwrap()),
        Arc::new(SystemClock),
        7,
    )
    .unwrap();
    assert!(!reopened.memory_projection_erase_pending().unwrap());
    assert!(reopened
        .memory_projection_cleanup_page(None, 64)
        .unwrap()
        .is_empty());
    drop(reopened);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn interrupted_erase_does_not_reimport_unmarked_memory() {
    use aikoql_kernel::{ForgetMode, Kernel, Subject, SystemClock};
    use std::sync::Arc;

    let root = tempfile::tempdir().unwrap();
    let memory = root.path().join("memory");
    std::fs::create_dir(&memory).unwrap();
    let handwritten = |name: &str, body: &str| {
        let path = memory.join(format!("{name}.md"));
        let text = format!("---\nname: {name}\ndescription: {name}\ntrust: user\n---\n\n{body}\n");
        std::fs::write(&path, &text).unwrap();
        (path, text)
    };
    let (old_path, old_text) = handwritten("deployment", "Orchid runway clearance");
    let local = |m: &mut Mcp, name, args| {
        let reply = m.call("tools/call", json!({"name": name, "arguments": args}));
        let body = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result");
        serde_json::from_str::<J>(body).unwrap()
    };
    let search = |m: &mut Mcp, query| local(m, "memory_search", json!({"query": query}));
    let open = || {
        Kernel::open(
            Arc::new(
                aikoql_storage_v2::AikoqlStorageEngineV2::open(root.path().join("db")).unwrap(),
            ),
            Arc::new(SystemClock),
            7,
        )
        .unwrap()
    };
    let owner = Subject::new("mcp-agent");
    let mut m = Mcp::serve(root.path());
    assert_eq!(
        search(&mut m, "orchid runway")["results"][0]["name"],
        "deployment"
    );
    drop(m);
    assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_text);

    let kernel = open();
    let imported = kernel
        .named_memories(&owner, "deployment", Some("mcp-agent"))
        .unwrap();
    assert_eq!(imported.len(), 1);
    // Stop at the durable erasure boundary without invoking the filesystem cleanup callback.
    kernel
        .forget(
            owner.clone(),
            &imported[0].koid,
            ForgetMode::Erase,
            None,
            None,
        )
        .unwrap();
    drop(kernel);

    handwritten("unrelated", "Pine maintenance schedule");
    for _ in 0..2 {
        let mut m = Mcp::serve(root.path());
        let erased = search(&mut m, "orchid runway");
        assert_eq!(
            erased["results"],
            json!([]),
            "erased content returned: {erased}"
        );
        assert_eq!(
            search(&mut m, "pine maintenance")["results"][0]["name"],
            "unrelated"
        );
        assert_eq!(local(&mut m, "purge_status", json!({}))["pending"], true);
        assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_text);
        drop(m);

        let kernel = open();
        assert!(kernel
            .named_memories(&owner, "deployment", Some("mcp-agent"))
            .unwrap()
            .is_empty());
        assert_eq!(
            kernel
                .named_memories(&owner, "unrelated", Some("mcp-agent"))
                .unwrap()
                .len(),
            1
        );
        assert!(kernel.memory_projection_erase_pending().unwrap());
    }

    std::fs::remove_file(old_path).unwrap();
    handwritten("fresh", "Cedar verification guide");
    let mut m = Mcp::serve(root.path());
    assert_eq!(
        search(&mut m, "cedar verification")["results"][0]["name"],
        "fresh"
    );
    assert_eq!(search(&mut m, "orchid runway")["results"], json!([]));
    drop(m);
    let kernel = open();
    assert_eq!(
        kernel
            .named_memories(&owner, "fresh", Some("mcp-agent"))
            .unwrap()
            .len(),
        1
    );
    assert!(!kernel.memory_projection_erase_pending().unwrap());
}

#[test]
fn managed_projection_is_repaired_without_restarting() {
    let root = tmp("projection-online");
    let mut m = Mcp::serve(&root);
    for ordinal in 0..65 {
        let unmarked = m.tool(
            "alice",
            "acme",
            "remember",
            json!({"type_name":"Memory", "properties":{"name":format!("unmarked-{ordinal}")}}),
        );
        assert!(unmarked["koid"].is_string(), "{unmarked}");
    }
    let note = m.store("alice", "acme", "handoff", "Committed decision.", None);
    let path = PathBuf::from(note["path"].as_str().expect("named memory path"));
    std::fs::remove_file(&path).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    loop {
        if let Ok(actual) = std::fs::read_to_string(&path) {
            assert!(actual.contains("Committed decision."), "{actual}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "projection was not repaired online"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(m);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn engineering_handoff_is_visible_only_to_its_participants() {
    let root = tmp("engineering-handoff");
    let mut m = Mcp::serve(&root);
    let task = m.tool(
        "alice",
        "acme",
        "remember",
        json!({
            "type_name":"aikoql:task", "properties":{"task":"Review the patch"}
        }),
    );
    assert!(task["koid"].is_string(), "{task}");
    let claim = m.tool("alice", "acme", "claim_task", json!({"task":task["koid"]}));
    assert_eq!(claim["holder"], "alice", "{claim}");
    let handoff = m.tool(
        "alice",
        "acme",
        "handoff_task",
        json!({
            "task":task["koid"], "to":"bob",
            "evidence":[{"source_artifact":"cargo test", "method":"agent_analysis"}],
            "engineering":{"repository":"team/project", "branch":"memory-repair",
                "revision":"abcdef", "failed_attempts":["First run timed out"]}
        }),
    );
    assert!(handoff["handoff_koid"].is_string(), "{handoff}");
    let receipt_args = json!({"koid":handoff["handoff_koid"]});
    let receipt = m.tool("bob", "acme", "get", receipt_args.clone());
    assert!(receipt["fence"].is_object(), "{receipt}");
    let engineering = &receipt["properties"]["engineering"];
    assert!(
        engineering["revision"]
            .as_str()
            .unwrap_or("")
            .contains("abcdef"),
        "{receipt}"
    );
    assert!(
        engineering["failed_attempts"][0]
            .as_str()
            .unwrap_or("")
            .contains("First run timed out"),
        "{receipt}"
    );
    let outsider = m.tool("charlie", "acme", "get", receipt_args);
    assert!(
        !outsider.to_string().contains("First run timed out"),
        "{outsider}"
    );
    drop(m);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn adaptive_diagnostics_do_not_count_other_run_memories() {
    let root = tmp("adaptive-diagnostics");
    let mut m = Mcp::serve(&root);
    let query = |m: &mut Mcp| {
        m.tool(
            "alice",
            "acme",
            "recall",
            json!({
                "query":"release forecast", "format":"compact", "workstream":"release",
                "adaptive":true, "fusion":"text", "max_tokens":768
            }),
        )
    };
    m.session("reader");
    let empty = query(&mut m);
    m.session("writer");
    for i in 0..28 {
        let saved = m.tool(
            "alice",
            "acme",
            "memory_store",
            json!({
                "name":format!("forecast-{i}"), "description":"release forecast",
                "content":"release forecast", "scope":"session","workstream":"release"
            }),
        );
        assert!(saved["koid"].is_string(), "{saved}");
    }
    m.session("reader");
    let filtered = query(&mut m);
    for field in [
        "items",
        "candidate_pool",
        "candidate_limit_reached",
        "expanded",
        "truncated",
    ] {
        assert_eq!(empty.get(field), filtered.get(field), "{field}: {filtered}");
    }
}
