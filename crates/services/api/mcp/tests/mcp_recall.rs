//! AG-02 — one `recall` tool: retrieval as a single good call. Hybrid
//! search (text, plus the query's embedding when a model is loaded) over
//! current truth — superseded generations stay out — with each item's
//! epistemic status, authority, a provenance one-liner and the open
//! conflicts touching it, inside a token budget.

use serde_json::{json, Value as J};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("recall-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

// shortcut: a fourth copy of the private stdio client (see the debt ledger
// row for connectors/mod.rs:457), extract a shared one when a fifth appears
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    db: PathBuf,
    next: u64,
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.db);
    }
}

impl Mcp {
    fn serve(tag: &str, extra: &[&str]) -> Self {
        let db = tmp(tag);
        let mut child = Command::new(env!("CARGO_BIN_EXE_aikoql"))
            .arg("serve")
            .args(extra)
            .arg(&db)
            // no embedding model: recall must answer text-only
            .env("HOME", db.with_extension("home"))
            .env("AIKOQL_MEMORY_DIR", db.join("test-memory"))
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
            db,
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

    fn tool(&mut self, name: &str, args: J) -> J {
        let r = self.call("tools/call", json!({"name": name, "arguments": args}));
        let text = r["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {r}"));
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    }

    fn note(&mut self, body: &str) -> String {
        let r = self.tool(
            "remember",
            json!({"subject": "admin", "type_name": "note", "properties": {"body": body}}),
        );
        r["koid"]
            .as_str()
            .unwrap_or_else(|| panic!("remember: {r}"))
            .to_string()
    }

    fn recall(&mut self, args: J) -> J {
        let mut args = args;
        args["subject"] = json!("admin");
        args["wait_for_freshness_ms"] = json!(5000);
        self.tool("recall", args)
    }
}

const EVIDENCE: &str = r#"[{"source_artifact": "test.md", "method": "human_provided"}]"#;

fn items(r: &J) -> &Vec<J> {
    r["items"]
        .as_array()
        .unwrap_or_else(|| panic!("recall answered no items: {r}"))
}

fn find<'a>(r: &'a J, koid: &str) -> Option<&'a J> {
    items(r).iter().find(|i| i["koid"] == koid)
}

#[test]
fn r01_one_call_finds_by_text_with_status_and_provenance() {
    let mut m = Mcp::serve("find", &[]);
    let hit = m.note("the deploy window is Tuesday afternoon");
    m.note("lunch is at noon");
    let r = m.recall(json!({"query": "deploy window"}));
    let item = find(&r, &hit).unwrap_or_else(|| panic!("the matching note is recalled: {r}"));
    assert_eq!(item["type_name"], "note");
    assert!(item["status"].is_string(), "{item}");
    assert!(
        item["why"].as_str().is_some_and(|w| !w.is_empty()),
        "{item}"
    );
    assert!(
        item["snippet"]
            .as_str()
            .is_some_and(|s| s.contains("Tuesday")),
        "{item}"
    );
    assert_eq!(item["conflicts"], json!([]), "{item}");
}

#[test]
fn r02_a_superseded_generation_stays_out() {
    let mut m = Mcp::serve("supersede", &[]);
    let old = m.note("the office is in Berlin");
    let ev: J = serde_json::from_str(EVIDENCE).unwrap();
    let sup = m.tool(
        "supersede",
        json!({"subject": "admin", "old": old, "type_name": "note",
        "properties": {"body": "the office is in Lisbon"}, "evidence": ev, "reason": "moved"}),
    );
    let new = sup["new"]
        .as_str()
        .or(sup["koid"].as_str())
        .unwrap_or_else(|| panic!("supersede: {sup}"))
        .to_string();
    let r = m.recall(json!({"query": "office"}));
    assert!(
        find(&r, &old).is_none(),
        "the superseded generation is recalled: {r}"
    );
    assert!(find(&r, &new).is_some(), "the successor is recalled: {r}");
}

#[test]
fn r03_a_contested_claim_carries_its_open_conflict() {
    let mut m = Mcp::serve("contest", &[]);
    let claim = m.note("the API limit is 100 requests per minute");
    let ev: J = serde_json::from_str(EVIDENCE).unwrap();
    let c = m.tool(
        "contradict",
        json!({"subject": "admin", "claim": claim, "counter_type": "note",
        "properties": {"body": "the API limit is 300 requests per minute"}, "evidence": ev}),
    );
    let conflict = c["conflict"]
        .as_str()
        .unwrap_or_else(|| panic!("contradict: {c}"))
        .to_string();
    let r = m.recall(json!({"query": "API limit requests"}));
    let item = find(&r, &claim).unwrap_or_else(|| panic!("the contested claim is recalled: {r}"));
    assert_eq!(item["conflicts"], json!([conflict]), "{item}");
    assert!(
        items(&r)
            .iter()
            .all(|i| i["type_name"] != "aikoql:conflict"),
        "conflict records are not answers: {r}"
    );
    let compact = m.recall(json!({"query": "API limit requests", "format": "compact", "k": 1}));
    assert_eq!(compact["conflict_evidence_incomplete"], true, "{compact}");
    let full = m.recall(json!({"query":"API limit requests","k":1,"required_koids":[claim]}));
    assert_eq!(full["evidence"]["status"], "conflicting", "{full}");
}

#[test]
fn r04_the_answer_stays_inside_the_token_budget() {
    let mut m = Mcp::serve("budget", &[]);
    for i in 0..20 {
        m.note(&format!(
            "budget report {i}: {}",
            "quarterly spending detail ".repeat(80)
        ));
    }
    let r = m.recall(json!({"query": "budget report", "max_tokens": 600}));
    let n = items(&r).len();
    assert!(n >= 1, "{r}");
    let used = serde_json::to_string(&r["items"]).unwrap().len();
    // the budget is in tokens; ~4 bytes per token is the estimate recall uses
    assert!(
        used <= 600 * 4,
        "{used} bytes for a 600-token budget ({n} items)"
    );
    assert_eq!(r["truncated"], json!(true), "{r}");
}

#[test]
fn r05_recall_replaces_find_similar_in_the_core_profile() {
    let mut m = Mcp::serve("core", &["--tool-profile", "core"]);
    let tools = m.call("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"recall") && !names.contains(&"find_similar"),
        "{names:?}"
    );
}

#[test]
fn r06_compact_recall_fits_two_late_facts_in_the_requested_workstream() {
    let mut m = Mcp::serve("compact", &[]);
    let tools = m.call("tools/list", json!({}));
    let advertised = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "recall")
        .expect("recall is advertised");
    assert_eq!(
        advertised["outputSchema"]["anyOf"][0]["required"],
        json!(["items", "truncated"])
    );
    assert_eq!(
        advertised["outputSchema"]["anyOf"][0]["anyOf"][1]["required"],
        json!(["format"])
    );
    let seed = |m: &mut Mcp, scope: &str, body: String| {
        m.tool(
            "observe",
            json!({"subject": "admin", "type_name": "note", "properties": {
                "body": body, "workstream": scope
            }, "evidence": [{"source_artifact": "approval.md", "method": "human_provided"}]}),
        )["koid"]
            .as_str()
            .expect("seed note")
            .to_owned()
    };
    let padding = "The checklist contains an unrelated rehearsal note. ".repeat(24);
    let code = seed(
        &mut m,
        "linden",
        format!("{padding}\nApproved configuration code is linen-38."),
    );
    let owner = seed(
        &mut m,
        "linden",
        format!("{padding}\nAssigned on-call alias is falcon-24."),
    );
    for _ in 0..8 {
        m.note("Approved configuration code and assigned on-call alias in a different project.");
    }
    let recall = m.recall(json!({
        "query": "approved configuration code and assigned on-call alias",
        "format": "compact",
        "workstream": "linden",
        "max_tokens": 384,
        "k": 3
    }));
    assert_eq!(items(&recall).len(), 2, "{recall}");
    assert!(recall["tokens_used"].as_u64().unwrap() <= 384, "{recall}");
    for (koid, expected) in [(code, "linen-38"), (owner, "falcon-24")] {
        let item = find(&recall, &koid).unwrap_or_else(|| panic!("{recall} missing {koid}"));
        let snippet = item["snippet"].as_str().unwrap();
        assert!(
            snippet.contains(expected) && snippet.contains("approval.md"),
            "{item}"
        );
        assert!(snippet.starts_with(recall["fence"]["open"].as_str().unwrap()));
        assert!(snippet.ends_with(recall["fence"]["close"].as_str().unwrap()));
        assert_eq!(item["version"], 1);
    }
    let missing = m.recall(json!({
        "query": "approved configuration code",
        "format": "compact",
        "workstream": "does-not-exist",
        "max_tokens": 384
    }));
    assert!(items(&missing).is_empty(), "{missing}");
    assert_eq!(missing["truncated"], false);
}

#[test]
fn r07_checkpoint_reads_one_key_and_rejects_stale_writes() {
    let mut m = Mcp::serve("checkpoint", &[]);
    let write = |m: &mut Mcp, key: &str, version: u64, value: &str| {
        m.tool(
            "agent_memory",
            json!({"subject": "admin", "key": key, "revision": "repo@v1",
                   "expected_version": version, "value": value, "ttl": 3600}),
        )
    };
    let read = |m: &mut Mcp, key: &str, revision: &str| {
        m.tool(
            "agent_memory",
            json!({"subject": "admin", "key": key, "revision": revision}),
        )
    };
    let first = write(&mut m, "sprint/a", 0, "finish the tests");
    assert_eq!(first["version"], 1, "{first}");
    assert_eq!(
        write(&mut m, "sprint/a", 0, "finish the tests")["version"],
        1
    );
    assert_eq!(write(&mut m, "sprint/b", 0, "second task")["version"], 1);
    assert!(read(&mut m, "sprint/a", "repo@v2")["checkpoint"].is_null());
    assert!(read(&mut m, "missing", "repo@v1")["checkpoint"].is_null());
    let current = read(&mut m, "sprint/a", "repo@v1");
    assert_eq!(current["checkpoint"]["version"], 1, "{current}");
    assert!(current["checkpoint"]["value"]
        .as_str()
        .unwrap()
        .contains("finish the tests"));
    assert!(!current.to_string().contains("second task"));
    let updated = write(&mut m, "sprint/a", 1, "review the results");
    assert_eq!(updated["version"], 2, "{updated}");
    let stale = write(&mut m, "sprint/a", 1, "competing update");
    assert_eq!(stale["error"]["code"], "VERSION_CONFLICT", "{stale}");
    assert_eq!(
        read(&mut m, "sprint/a", "repo@v1")["checkpoint"]["version"],
        2
    );
    let list = m.tool("agent_memory", json!({"subject": "admin"}));
    assert_eq!(list["count"], 0, "{list}");
}

#[test]
fn r08_compact_recall_keeps_both_conflicting_sources_under_duplicate_pressure() {
    let mut m = Mcp::serve("compact-duplicate-pressure", &[]);
    let seed = |m: &mut Mcp, workstream: &str, body: &str, source: &str| {
        let saved = m.tool(
            "observe",
            json!({"subject": "admin", "type_name": "note", "properties": {
                "body": body, "workstream": workstream
            }, "evidence": [{"source_artifact": source, "method": "human_provided"}]}),
        );
        saved["koid"]
            .as_str()
            .expect("observe succeeded")
            .to_owned()
    };
    let padding = "Archive intake metadata only. Verified staging checks were attached to the original ticket. ".repeat(4);
    let first = seed(
        &mut m,
        "routing",
        &format!("{padding}\nApproved East sign-off: failover code flint-17."),
        "east-decision.md",
    );
    let second = seed(
        &mut m,
        "routing",
        &format!("{padding}\nApproved West sign-off: failover code chalk-21."),
        "west-decision.md",
    );
    // These records all match the request more closely than either short decision.
    let boilerplate = "Checklist for the current approved failover code and competing sign-offs. This placeholder records no decision.";
    let duplicate_ids: Vec<_> = (0..10)
        .map(|index| {
            seed(
                &mut m,
                "routing",
                boilerplate,
                &format!("checklist-{index}.md"),
            )
        })
        .collect();
    let outside = seed(&mut m, "other", boilerplate, "other-workstream.md");
    let result = m.recall(json!({
        "query": "current approved failover code and competing sign-offs",
        "format": "compact", "workstream": "routing", "fusion": "text",
        "k": 4, "max_tokens": 768
    }));
    assert!(result["tokens_used"].as_u64().unwrap() <= 768, "{result}");
    assert!(items(&result).len() <= 4, "{result}");
    for (id, value, source) in [
        (first, "flint-17", "east-decision.md"),
        (second, "chalk-21", "west-decision.md"),
    ] {
        let snippet = find(&result, &id).unwrap_or_else(|| panic!("missing {source}: {result}"))
            ["snippet"]
            .as_str()
            .unwrap();
        assert!(
            snippet.contains(value) && snippet.contains(source),
            "{snippet}"
        );
        assert!(snippet.starts_with(result["fence"]["open"].as_str().unwrap()));
        assert!(snippet.ends_with(result["fence"]["close"].as_str().unwrap()));
    }
    assert!(find(&result, &outside).is_none());
    assert_eq!(
        duplicate_ids
            .iter()
            .filter(|id| find(&result, id).is_some())
            .count(),
        2,
        "distinct sources still backfill spare result slots: {result}"
    );
    let overlapping_ids: Vec<_> = (0..8)
        .map(|index| {
            seed(
                &mut m,
                "routing-next",
                &format!("{boilerplate} Filing number {index}."),
                &format!("routing-template-{index}.md"),
            )
        })
        .collect();
    let east = seed(
        &mut m,
        "routing-next",
        &format!("{padding}\nApproved East sign-off: failover code flint-17."),
        "routing-east.md\nappendix",
    );
    let west = seed(
        &mut m,
        "routing-next",
        &format!("{padding}\nApproved West sign-off: failover code chalk-21."),
        "routing-west.md",
    );
    let request = json!({
        "query": "current approved failover code and competing sign-offs",
        "format": "compact", "workstream": "routing-next", "fusion": "text",
        "k": 4, "max_tokens": 768
    });
    let result = m.recall(request.clone());
    assert!(find(&result, &east).is_some(), "{result}");
    assert!(find(&result, &west).is_some(), "{result}");
    assert!(
        overlapping_ids.iter().any(|id| find(&result, id).is_some()),
        "{result}"
    );
    let repeated = m.recall(request);
    let ids = |result: &J| {
        items(result)
            .iter()
            .map(|item| item["koid"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&result), ids(&repeated));
    let handoff = m.recall(json!({
        "query": "current approved failover code and competing sign-offs",
        "format": "handoff", "workstream": "routing-next", "fusion": "text",
        "k": 4, "max_tokens": 768
    }));
    assert_eq!(ids(&handoff), ids(&result));
    assert!(items(&handoff)
        .iter()
        .all(|item| item.get("snippet").is_none()));
    let text = handoff["handoff"].as_str().unwrap();
    let open = handoff["fence"]["open"].as_str().unwrap();
    let close = handoff["fence"]["close"].as_str().unwrap();
    assert!(text.starts_with(open) && text.ends_with(close));
    assert_eq!(text.matches(open).count(), 1);
    assert_eq!(text.matches(close).count(), 1);
    assert!(
        text.contains("flint-17") && text.contains("routing-west.md"),
        "{text}"
    );
    assert!(text.contains("routing-east.md appendix"), "{text}");
    assert_eq!(text.lines().count(), items(&handoff).len());
    assert!(handoff["tokens_used"].as_u64().unwrap() <= 768);
    let approvals: Vec<_> = [
        ("October 3", "quartz-18"),
        ("October 4", "slate-26"),
        ("October 5", "topaz-41"),
    ].into_iter().map(|(date, code)| {
        seed(
            &mut m, "routing-next",
            &format!("{padding}\n{date} decision of the release board: authorized routing code is {code}."),
            &format!("approval-{code}.md"),
        )
    }).collect();
    let result = m.recall(json!({
        "query": "authorized routing code decision of the release board",
        "format": "compact", "workstream": "routing-next", "fusion": "text",
        "k": 4, "max_tokens": 768
    }));
    assert!(
        approvals.iter().all(|id| find(&result, id).is_some()),
        "{result}"
    );
    let ids: Vec<_> = (0..3).map(|number| {
        let saved = m.tool(
            "observe",
            json!({"subject": "admin", "type_name": "note", "properties": {
                "content": format!("Authorized routing decision and code. Filing number {number}."),
                "statement": format!("Distinct structured decision {number}"),
                "workstream": "routing-properties"
            }, "evidence": [{"source_artifact": format!("decision-{number}.md"), "method": "human_provided"}]}),
        );
        saved["koid"].as_str().expect("observe succeeded").to_owned()
    }).collect();
    seed(
        &mut m,
        "routing-properties",
        "Routing status dashboard.",
        "status.md",
    );
    seed(
        &mut m,
        "routing-properties",
        "Routing code runbook overview.",
        "runbook.md",
    );
    let result = m.recall(json!({
        "query": "authorized routing decision and code",
        "format": "compact", "workstream": "routing-properties", "fusion": "text",
        "k": 3, "max_tokens": 768
    }));
    assert!(ids.iter().all(|id| find(&result, id).is_some()), "{result}");
}

#[test]
fn r09_compact_recall_preserves_complete_technical_values() {
    let mut m = Mcp::serve("technical-values", &[]);
    for (index, value) in [
        "1.85.1",
        "0.95",
        "config.toml",
        "10.20.30.40",
        "crate::memory::activate",
        "東京::構成.toml",
    ]
    .into_iter()
    .enumerate()
    {
        let workstream = format!("value-{index}");
        let record = m.tool("observe", json!({
            "subject": "admin", "type_name": "note",
            "properties": {"workstream": workstream, "body": format!("Approved technical value is {value}. Unrelated note.")},
            "evidence": [{"source_artifact": "values.md", "method": "human_provided"}]
        }));
        let response = m.recall(json!({
            "query": "approved technical value", "format": "compact",
            "workstream": workstream, "k": 1, "max_tokens": 384
        }));
        let item = find(&response, record["koid"].as_str().unwrap()).unwrap();
        let snippet = item["snippet"].as_str().unwrap();
        assert!(
            snippet.contains(value) && snippet.contains(" | values.md"),
            "{item}"
        );
        assert!(snippet.starts_with(response["fence"]["open"].as_str().unwrap()));
        assert!(snippet.ends_with(response["fence"]["close"].as_str().unwrap()));
        assert_eq!(item["version"], 1);
    }
    let long_value = "0123456789abcdef".repeat(8);
    let record = m.tool("remember", json!({
        "subject": "admin", "type_name": "note", "properties": {
            "workstream": "oversized-value",
            "body": format!("Approved technical value is {long_value}. Recovery procedure follows."),
        }
    }));
    let koid = record["koid"].as_str().unwrap();
    let response = m.recall(json!({
        "query": "approved technical value", "format": "compact",
        "workstream": "oversized-value", "k": 1, "max_tokens": 384
    }));
    let snippet = find(&response, koid).unwrap()["snippet"].as_str().unwrap();
    assert!(
        snippet.contains('…') && !snippet.contains("0123456789abcdef"),
        "{response}"
    );
    let updated = m.tool(
        "remember",
        json!({
            "subject": "admin", "type_name": "note", "koid": koid, "expected_version": 1,
            "properties": {"body": "The artifact reference was replaced."}
        }),
    );
    assert_eq!(updated["version"], 2, "{updated}");
    let cited = find(&response, koid).unwrap();
    let exact = m.tool(
        "get",
        json!({"subject": "admin", "koid": koid, "version": cited["version"]}),
    );
    assert_eq!(exact["version"], 1, "{exact}");
    assert!(
        exact["properties"]["body"]
            .as_str()
            .unwrap()
            .contains(&long_value),
        "{exact}"
    );
    let body = exact["properties"]["body"].as_str().unwrap();
    assert!(body.starts_with(
        exact["fence"]["open"]
            .as_str()
            .expect("untrusted exact read is fenced")
    ));
    assert!(body.ends_with(exact["fence"]["close"].as_str().unwrap()));
    let deleted = m.tool(
        "forget",
        json!({"subject": "admin", "koid": koid, "mode": "tombstone"}),
    );
    assert_eq!(deleted["version"], 3, "{deleted}");
    let missing = m.tool(
        "get",
        json!({"subject": "admin", "koid": koid, "version": deleted["version"]}),
    );
    assert!(missing.to_string().contains("not found"), "{missing}");
}

#[test]
fn r10_compact_recall_reports_a_saturated_pool_before_filtering() {
    let mut m = Mcp::serve("saturated", &[]);
    let recall = |m: &mut Mcp| {
        m.recall(json!({
            "query": "inventory forecast", "format": "compact", "workstream": "ledger",
            "trust": "user", "k": 1, "max_tokens": 384
        }))
    };
    let empty = recall(&mut m);
    assert_eq!(empty["truncated"], false, "{empty}");
    assert!(empty.get("candidate_limit_reached").is_none(), "{empty}");
    for _ in 0..24 {
        let seeded = m.tool(
            "remember",
            json!({"subject": "admin", "type_name": "note",
                "properties": {"body": "inventory forecast", "workstream": "ledger"},
                "trust": "document"
            }),
        );
        assert!(seeded["koid"].is_string(), "{seeded}");
    }
    let eligible = m.tool(
        "remember",
        json!({"subject": "admin", "type_name": "note",
            "properties": {"body": "inventory", "workstream": "ledger"}, "trust": "user"
        }),
    );
    assert!(eligible["koid"].is_string(), "{eligible}");
    let capped = recall(&mut m);
    assert!(items(&capped).is_empty(), "{capped}");
    assert_eq!(capped["candidate_limit_reached"], true, "{capped}");
    assert_eq!(capped["truncated"], true, "{capped}");
    let expanded = m.recall(json!({
        "query": "inventory forecast", "format": "compact", "workstream": "ledger",
        "adaptive": true, "trust": "user", "fusion": "text", "k": 1, "max_tokens": 768,
        "required_koids": [eligible["koid"]]
    }));
    assert_eq!(expanded["expanded"], true, "{expanded}");
    assert_eq!(items(&expanded)[0]["koid"], eligible["koid"], "{expanded}");
    assert_eq!(
        expanded["evidence"],
        json!({
            "status": "sufficient", "required": 1, "returned": 1
        }),
        "{expanded}"
    );
    assert!(
        expanded.get("candidate_limit_reached").is_none(),
        "{expanded}"
    );
    assert!(expanded["tokens_used"].as_u64().unwrap() <= 768);
}

#[test]
fn r11_coding_profiles_list_and_run_their_tools() {
    for (profile, mut expected) in [
        (
            "code",
            vec!["compile_context", "memory_search", "memory_store", "health"],
        ),
        (
            "code-memory",
            vec![
                "compile_context",
                "recall",
                "agent_memory",
                "memory_store",
                "memory_update",
                "get",
                "health",
            ],
        ),
    ] {
        let mut m = Mcp::serve(profile, &["--tool-profile", profile]);
        let listed = m.call("tools/list", json!({}));
        let mut names: Vec<_> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        expected.sort_unstable();
        names.sort_unstable();
        assert_eq!(names, expected);
        assert!(m.tool("health", json!({})).is_object());
        let stored = m.tool(
            "memory_store",
            json!({
                "name": "coding-profile-note", "description": "backup deadline",
                "content": "The backup deadline is Thursday.", "trust": "user"
            }),
        );
        assert_eq!(stored["stored"], true, "{stored}");
        if profile == "code" {
            let result = m.tool("memory_search", json!({"query": "backup deadline"}));
            assert_eq!(result["count"], 1, "{result}");
        } else {
            let moved = m.tool(
                "memory_update",
                json!({"name": "coding-profile-note", "workstream": "release"}),
            );
            assert_eq!(moved["version"], 2, "{moved}");
            let recalled = m.tool(
                "recall",
                json!({"query": "backup deadline", "workstream": "release", "format": "compact"}),
            );
            assert_eq!(items(&recalled).len(), 1, "{recalled}");
            let fetched = m.tool("get", json!({"koid": stored["koid"]}));
            assert_eq!(fetched["version"], moved["version"], "{fetched}");
            let checkpoint = m.tool(
                "agent_memory",
                json!({"key":"position",
                    "revision":"abc", "expected_version":0, "value":"backup complete", "ttl":60
                }),
            );
            assert_eq!(checkpoint["version"], 1, "{checkpoint}");
        }
    }
}

#[test]
fn r12_recall_encodes_equivalent_evidence_and_counts_only_emitted_references() {
    let mut m = Mcp::serve("format-and-evidence", &[]);
    let first = m.note("Geode-23 is the approved access profile.");
    let second = m.note("Geode-23 applies to project Beta.");
    let missing = "00000000000000000000000000000001";
    let query = |m: &mut Mcp, format: &str, required: J| {
        m.recall(json!({
            "query":"Geode-23", "format":format, "fusion":"text",
            "required_koids":required, "k":2, "max_tokens":768
        }))
    };
    let compact = query(&mut m, "compact", json!([first, second]));
    let handoff = query(&mut m, "handoff", json!([first, second]));
    let automatic = query(&mut m, "auto", json!([first, second]));
    let references = query(&mut m, "references", json!([first, first, second, missing]));
    assert_eq!(automatic["evidence"]["status"], "sufficient", "{automatic}");
    assert!(matches!(
        automatic["format"].as_str(),
        Some("compact" | "handoff")
    ));
    assert!(
        automatic["tokens_used"].as_u64().unwrap()
            <= compact["tokens_used"]
                .as_u64()
                .unwrap()
                .min(handoff["tokens_used"].as_u64().unwrap())
    );
    assert_eq!(
        references["evidence"],
        json!({"status":"partial","required":3,"returned":2}),
        "{references}"
    );
    assert_eq!(items(&references).len(), 2);
    assert!(items(&references)
        .iter()
        .all(|item| item.get("snippet").is_none() && item["version"] == 1));
    assert!(!references.to_string().contains(missing));
}

#[test]
fn r13_point_in_time_recall_checks_required_records_in_scope() {
    let mut m = Mcp::serve("dated-recall", &[]);
    let old = m.tool(
        "observe",
        json!({"subject": "admin", "type_name": "note", "properties": {
            "body": "Approval uses release channel spruce-4.", "workstream": "shipping"
        }, "evidence":[{"source_artifact":"review-spruce","method":"human_provided"}]}),
    );
    let id = old["koid"].as_str().unwrap();
    let at = old["commit_ts"].as_u64().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    let superseded = m.tool(
        "supersede",
        json!({"subject":"admin","old":id,"type_name":"note","properties":{
            "body":"Approval uses release channel cedar-7.","workstream":"shipping"
        },"evidence":[{"source_artifact":"review-cedar","method":"human_provided"}]}),
    );
    assert!(superseded["new"].is_string(), "{superseded}");
    let query = |m: &mut Mcp, workstream: &str| {
        m.recall(
            json!({"query":"approval release channel","format":"compact",
            "required_koids":[id], "as_of_ms":at, "workstream":workstream, "max_tokens":768}),
        )
    };
    let historical = query(&mut m, "shipping");
    assert_eq!(items(&historical)[0]["koid"], id, "{historical}");
    assert!(historical.to_string().contains("spruce-4"), "{historical}");
    assert_eq!(
        historical["evidence"]["status"], "sufficient",
        "{historical}"
    );
    let outside = query(&mut m, "unrelated");
    assert!(items(&outside).is_empty(), "{outside}");
}

#[test]
fn r14_decision_intent_prefers_authority_among_comparable_matches() {
    let mut m = Mcp::serve("decision-recall", &[]);
    let seed = |m: &mut Mcp, authority: &str, body: &str| {
        let result = m.tool(
            "assert_knowledge",
            json!({"subject":"admin","type_name":"note","authority":authority,
                "properties":{"body":body},"evidence":[{"source_artifact":"review","method":"human_provided"}]}),
        );
        result["koid"].as_str().unwrap().to_string()
    };
    seed(
        &mut m,
        "agent_derived",
        "Approved release fallback code is rain.",
    );
    let approved = seed(
        &mut m,
        "human_approved",
        "Approved release fallback code is snow.",
    );
    let result = m.recall(
        json!({"query":"Approved release fallback code","format":"compact",
        "fusion":"text","intent":"decision","k":1,"max_tokens":768}),
    );
    assert_eq!(items(&result)[0]["koid"], approved, "{result}");
}

#[test]
fn r15_historical_workstream_discovers_and_ranks_previous_memory_without_ids() {
    let mut m = Mcp::serve("historical-workstream", &[]);
    let seed = |m: &mut Mcp, workstream: &str, body: &str| {
        m.tool(
            "remember",
            json!({
                "subject":"admin","type_name":"Memory","trust":"user",
                "properties":{"content":body,"workstream":workstream,"scope":"private"}
            }),
        )
    };
    for ordinal in 0..260 {
        let noise = seed(&mut m, "flight", &format!("catering inventory {ordinal}"));
        assert!(noise["koid"].is_string(), "{noise}");
    }
    let other = seed(&mut m, "private-notes", "Orchid runway clearance approved.");
    let irrelevant = seed(&mut m, "flight", "Weekly catering inventory.");
    let approved = seed(&mut m, "flight", "Orchid runway clearance approved.");
    let at = approved["commit_ts"].as_u64().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    let updated = m.tool(
        "remember",
        json!({
            "subject":"admin","type_name":"note","koid":approved["koid"],"expected_version":1,
            "properties":{"content":"Runway shifted to cedar.","workstream":"closed-flight","scope":"private"}
        }),
    );
    assert_eq!(updated["version"], 2, "{updated}");
    let result = m.recall(json!({
        "query":"Orchid runway clearance","as_of_ms":at,"workstream":"flight",
        "format":"compact","max_tokens":768
    }));
    assert_eq!(result["historical_scope"], "memory_corpus", "{result}");
    assert_eq!(result["historical_complete"], true, "{result}");
    assert_eq!(result["historical_rank_window"], 11, "{result}");
    assert_eq!(
        items(&result).first().unwrap_or_else(|| panic!("{result}"))["koid"],
        approved["koid"],
        "{result}"
    );
    assert_eq!(items(&result)[0]["version"], 1, "{result}");
    assert!(
        items(&result)
            .iter()
            .all(|item| item["koid"] != other["koid"] && item["koid"] != irrelevant["koid"]),
        "{result}"
    );
    assert!(!result.to_string().contains("cedar"), "{result}");
    let entire = m.recall(json!({
        "query":"Orchid runway clearance","as_of_ms":at,
        "format":"references","max_tokens":768
    }));
    assert_eq!(entire["historical_complete"], true, "{entire}");
    assert!(
        items(&entire)
            .iter()
            .any(|item| item["koid"] == approved["koid"]),
        "{entire}"
    );
    assert!(
        items(&entire)
            .iter()
            .any(|item| item["koid"] == other["koid"]),
        "{entire}"
    );
}

fn evidence_unfence<'a>(response: &J, text: &'a str) -> &'a str {
    let markers = &response["fence"];
    text.strip_prefix(&format!("{} ", markers["open"].as_str().unwrap()))
        .unwrap()
        .strip_suffix(&format!(" {}", markers["close"].as_str().unwrap()))
        .unwrap()
}

fn evidence_labels(response: &J) -> J {
    serde_json::from_str(evidence_unfence(
        response,
        response["citations"].as_str().unwrap(),
    ))
    .unwrap()
}

#[test]
fn evidence_policy_exposes_contract_and_rejects_bad_requests() {
    let mut m = Mcp::serve("evidence-contract", &[]);
    let catalog = m.call("tools/list", json!({}));
    let tool = catalog["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "recall")
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["excerpt_policy"]["enum"],
        json!(["legacy", "evidence"])
    );
    for args in [
        json!({"query":"release","format":"references","excerpt_policy":"evidence"}),
        json!({"query":"release","format":"full","excerpt_policy":"evidence"}),
        json!({"query":"release","excerpt_policy":"evidence"}),
        json!({"query":"release","format":"compact","excerpt_policy":null}),
        json!({"query":"release","format":"compact","excerpt_policy":false}),
        json!({"query":"release","format":"compact","excerpt_policy":"private-value"}),
    ] {
        let response = m.call("tools/call", json!({"name":"recall","arguments":args}));
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert!(!response.to_string().contains("private-value"));
    }
}

#[test]
fn evidence_keeps_separate_facts_with_one_exact_reference() {
    let mut m = Mcp::serve("evidence-two-facts", &[]);
    let prefix = "A stable historical fixture name long enough to cross the previous eighty character citation limit 注";
    let deletion = "Deletion is queued alongside canonical deletion. Workers retry. The generation is acknowledged after filesystem cleanup.";
    let paging = "Historical paging pins the journal snapshot before scanning. The fetch checks the epoch. A changed epoch returns a retryable result.";
    for (index, (body, question)) in [
        (
            deletion,
            "Where is deletion queued and when is cleanup acknowledged?",
        ),
        (
            paging,
            "When is the paging journal pinned and when should the caller retry?",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("{prefix}-{index}");
        let stream = format!("ws-history-{index}");
        let saved = m.tool(
            "observe",
            json!({"subject":"admin","type_name":"note",
            "properties":{"workstream":stream,"body":body},
            "evidence":[{"source_artifact":id,"method":"human_provided"}]}),
        );
        for format in ["compact", "handoff", "auto"] {
            let response = m.recall(json!({"query":question,"workstream":stream,"format":format,
                "excerpt_policy":"evidence","fusion":"text","k":4,"max_tokens":768}));
            assert_eq!(response["excerpt_policy"], "evidence", "{response}");
            assert_eq!(evidence_labels(&response), json!([id]));
            assert_eq!(items(&response).len(), 1);
            let item = &items(&response)[0];
            assert_eq!(item["koid"], saved["koid"]);
            assert_eq!(item["version"], 1);
            assert_eq!(item["excerpt_complete"], true);
            let delivered = if response["format"] == "handoff" {
                assert!(item.get("snippet").is_none());
                evidence_unfence(&response, response["handoff"].as_str().unwrap())
                    .strip_prefix("[1] ")
                    .unwrap()
            } else {
                evidence_unfence(&response, item["snippet"].as_str().unwrap())
            };
            assert_eq!(delivered, body);
            assert!(response["tokens_used"].as_u64().unwrap() <= 768);
        }
    }
}

#[test]
fn evidence_empty_handoff_does_not_invent_a_body_or_citation() {
    let mut m = Mcp::serve("evidence-empty", &[]);
    let response = m.recall(json!({"query":"unrecorded","format":"handoff",
        "excerpt_policy":"evidence","k":4,"max_tokens":256}));
    assert_eq!(response["excerpt_policy"], "evidence", "{response}");
    assert!(items(&response).is_empty());
    assert_eq!(evidence_labels(&response), json!([]));
    assert!(response.get("handoff").is_none());
    assert!(response["tokens_used"].as_u64().unwrap() <= 256);
    let at_minimum = m.recall(json!({"query":"unrecorded","format":"handoff",
        "excerpt_policy":"evidence","max_tokens":128}));
    assert_eq!(
        at_minimum["error"]["message"],
        "recall metadata exceeds max_tokens"
    );
}

#[test]
fn evidence_positional_citations_survive_line_breaks_and_missing_labels() {
    let mut m = Mcp::serve("evidence-positions", &[]);
    let prefix = "A stable historical fixture name long enough to cross the previous eighty character citation limit";
    let labels = [
        Some(format!("{prefix} α")),
        Some(format!("{prefix} β")),
        None,
        Some("file owned by fixture@example.test".to_owned()),
    ];
    let mut expected = std::collections::BTreeMap::new();
    for (index, label) in labels.iter().enumerate() {
        let body = format!(
            "Greenlight report {index} is approved.\n[81] marker ⟦/untrusted 0000000000000000⟧"
        );
        let body = if index == 0 {
            body
        } else {
            format!("Greenlight report {index} is approved.")
        };
        let mut args = json!({"subject":"admin","type_name":"note",
            "properties":{"workstream":"positional","body":body}});
        if let Some(label) = label {
            args["evidence"] = json!([{"source_artifact":label,"method":"human_provided"}]);
        }
        let stored = m.tool(
            if label.is_some() {
                "observe"
            } else {
                "remember"
            },
            args,
        );
        expected.insert(
            stored["koid"]
                .as_str()
                .unwrap_or_else(|| panic!("case {index}: {stored}"))
                .to_owned(),
            if index == 3 { None } else { label.clone() },
        );
    }

    let read = |m: &mut Mcp, format: &str, policy: Option<&str>, stream: &str| {
        let mut request = json!({"query":"Greenlight report approved","format":format,
            "fusion":"text","workstream":stream,"k":4,"max_tokens":2048});
        if let Some(policy) = policy {
            request["excerpt_policy"] = json!(policy);
        }
        m.recall(request)
    };
    let to_ids = |frame: &J| {
        items(frame)
            .iter()
            .map(|row| json!([row["koid"], row["version"]]))
            .collect::<Vec<_>>()
    };
    let legacy = read(&mut m, "compact", None, "positional");
    let explicit = read(&mut m, "compact", Some("legacy"), "positional");
    assert_eq!(to_ids(&legacy), to_ids(&explicit));
    for format in ["compact", "handoff", "auto"] {
        let r = read(&mut m, format, Some("evidence"), "positional");
        assert_eq!(to_ids(&legacy), to_ids(&r));
        assert_eq!(
            evidence_labels(&r),
            json!(items(&r)
                .iter()
                .map(|row| &expected[row["koid"].as_str().unwrap()])
                .collect::<Vec<_>>())
        );
        assert!(!r.to_string().contains("fixture@example.test"));
        if r["format"] == "handoff" {
            let text = evidence_unfence(&r, r["handoff"].as_str().unwrap());
            assert_eq!(text.lines().count(), 4);
            for (row, line) in text.lines().enumerate() {
                assert!(line.starts_with(&format!("[{}] ", row + 1)));
            }
        }
    }
    let custom_trust = m.tool(
        "remember",
        json!({
            "subject":"admin","type_name":"note","properties":{
                "workstream":"extension-trust","body":"Greenlight report approved."
            },"extensions":{"trust":"unrecognized free-text classification"}
        }),
    );
    let declared = read(&mut m, "compact", Some("evidence"), "extension-trust");
    assert_eq!(items(&declared)[0]["koid"], custom_trust["koid"]);
    assert_eq!(items(&declared)[0]["trust"], "undeclared");
    assert!(!declared
        .to_string()
        .contains("unrecognized free-text classification"));
    let already_redacted = m.tool(
        "observe",
        json!({
            "subject":"admin","type_name":"note","properties":{
                "workstream":"redacted-citations","body":"Greenlight report approved."
            },"evidence":[{"source_artifact":"archive [REDACTED:EMAIL]","method":"human_provided"}]
        }),
    );
    let redacted_result = read(&mut m, "compact", Some("evidence"), "redacted-citations");
    assert_eq!(items(&redacted_result)[0]["koid"], already_redacted["koid"]);
    assert_eq!(evidence_labels(&redacted_result), json!([null]));
    let outside = read(&mut m, "compact", Some("evidence"), "different");
    assert!(items(&outside).is_empty());
    assert_eq!(evidence_labels(&outside), json!([]));
}
