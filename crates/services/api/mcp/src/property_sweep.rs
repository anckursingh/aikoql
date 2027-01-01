//! Every registered tool, called by a session that a policy hides `ssn`
//! from, never answers with the hidden value: not in a result, not in an
//! error, not in the audit log. Arguments come from each tool's own input
//! schema, so a tool added later is swept without being listed here. A
//! control run without the rule proves the sweep reaches the value at all.

use crate::session::{inject_session_forced, McpSession, TrustMode};
use crate::{json, Kernel, J};
use aikoql_kernel::{Metadata, RememberRequest, Subject, Value};
use std::sync::Arc;

const CANARY: &str = "CANARY-7f3a-ssn";

fn meta(t: &str) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

/// A store holding one Person with the canary, and (with `rule`) a policy
/// hiding `ssn` from the admin role the sweeping session carries.
fn store(rule: bool) -> (Arc<Kernel>, [String; 2], String) {
    // live text and vector indexes: searches take their index paths
    let k = crate::chat::stub::kernel();
    let root = Subject::with_roles("root", &["admin"]);
    let mut p = RememberRequest::create(root.clone(), meta("Person"));
    p.properties
        .insert("name".into(), Value::Text("Ann".into()));
    p.properties
        .insert("ssn".into(), Value::Text(CANARY.into()));
    let first = k.remember(p).unwrap().koid;
    // a second one it knows, so walks and neighbourhoods have an edge to follow
    let mut q = RememberRequest::create(root.clone(), meta("Person"));
    q.properties
        .insert("name".into(), Value::Text("Ann B".into()));
    q.properties
        .insert("ssn".into(), Value::Text(CANARY.into()));
    q.relationships = vec![aikoql_kernel::RelationshipRef {
        rel_type: "knows".into(),
        target: first,
        direction: aikoql_kernel::Direction::Outbound,
    }];
    let koid = [k.remember(q).unwrap().koid.to_hex(), first.to_hex()];
    if rule {
        let mut r = RememberRequest::create(root, meta("aikoql:policy"));
        for (key, v) in [
            ("name", "hide-ssn"),
            ("effect", "deny"),
            ("principal", "admin"),
            ("action", "read"),
            ("resource_type", "Person"),
        ] {
            r.properties.insert(key.into(), Value::Text(v.into()));
        }
        r.properties.insert(
            "properties".into(),
            Value::List(vec![Value::Text("ssn".into())]),
        );
        k.remember(r).unwrap();
    }
    crate::tools::query::wait_fresh(&k, 5000);
    let db = crate::sources::testkit::tmp_db("sweep");
    (k, koid, db.to_str().unwrap().to_string())
}

/// A value of the shape the schema asks for, pointed at the seeded objects.
fn arg(name: &str, schema: &J, koid: &[String; 2]) -> J {
    let ty = schema["type"].as_str().unwrap_or("string");
    if let Some(e) = schema["enum"].as_array().and_then(|e| e.first()) {
        return e.clone();
    }
    let about = |s: &J| s["description"].as_str().unwrap_or("").to_lowercase();
    let names_an_object = |n: &str, s: &J| {
        n.contains("koid") || n == "id" || about(s).contains("koid") || about(s).contains("hex")
    };
    match ty {
        "integer" => json!(2),
        "number" => json!(0.5),
        "boolean" => json!(false),
        "object" => json!({}),
        "array" => match name {
            n if names_an_object(n, schema) || names_an_object(n, &schema["items"]) => {
                json!(koid)
            }
            n if n.ends_with("ids") || n == "sources" => json!(koid),
            "types" | "type_names" => json!(["Person"]),
            _ => json!([]),
        },
        _ => json!(match name {
            n if names_an_object(n, schema) => koid[0].as_str(),
            "target" | "start" | "a" | "b" | "source" | "from" | "to" => koid[0].as_str(),
            "statement" => "MATCH Person RETURN *",
            "type" | "type_name" | "class" | "entity_type" | "resource_type" => "Person",
            "subject" | "agent_id" | "principal" => "bob",
            "rel_type" | "relationship" | "rel" => "knows",
            _ => "Ann",
        }),
    }
}

fn tools() -> Vec<(String, J)> {
    crate::tool_registry::tools_list()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap().to_string(),
                t["inputSchema"].clone(),
            )
        })
        .collect()
}

/// Arguments for `tool`: every property the schema lists, or only the
/// required ones (a filled optional often fails the tool's own checks).
fn args_for(tool: &str, schema: &J, koid: &[String; 2], all: bool) -> J {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut args = serde_json::Map::new();
    if let Some(props) = schema["properties"].as_object() {
        for (n, s) in props {
            // an empty vector is a vector: it would stand in for the text
            if (all || required.contains(&n.as_str()) || n.contains("koid")) && n != "vector" {
                args.insert(n.clone(), arg(n, s, koid));
            }
        }
    }
    let extra = match tool {
        "aikoql" | "explain_query" => json!({"query": "MATCH Person RETURN *"}),
        "find_similar" => json!({"text": "Ann"}),
        "evidence_pack" | "compliance_report" => json!({"framework": "gdpr"}),
        "batch" => {
            json!({"operations": [{"op": "relate", "from": koid[0], "to": koid[1], "rel_type": "x"}]})
        }
        _ => json!({}),
    };
    for (n, v) in extra.as_object().unwrap() {
        args.insert(n.clone(), v.clone());
    }
    J::Object(args)
}

/// What `tool` answers bob, every word of it, and the audit log after.
fn answer(tool: &str, schema: &J, rule: bool, all: bool) -> String {
    let (k, koid, db) = store(rule);
    let args = args_for(tool, schema, &koid, all);
    let mut session = McpSession {
        agent_id: "bob".into(),
        roles: vec!["admin".into()],
        trust_mode: TrustMode::Tcp,
        ..Default::default()
    };
    let mut args = inject_session_forced(&args, &session);
    // files the tools write land in this run's own directory, not the crate's
    let dir = std::path::Path::new(&db)
        .parent()
        .unwrap()
        .to_str()
        .unwrap();
    args["confine_paths"] = json!(false);
    args["memory_dir"] = json!(dir);
    let txns: crate::tools::TxnRegistry = crate::Mutex::new(crate::HashMap::new());
    let out = crate::tool_registry::call_tool(&k, tool, &args, &db, &mut session, None, &txns);
    let audit = std::fs::read_to_string(crate::audit::audit_log_path(&db)).unwrap_or_default();
    let _ = std::fs::remove_dir_all(std::path::Path::new(&db).parent().unwrap());
    format!("{out:?}\n{audit}")
}

#[test]
fn no_registered_tool_answers_with_a_hidden_value() {
    let all = tools();
    assert!(
        all.len() > 50,
        "the registry lists its tools: {}",
        all.len()
    );
    let mut reached = Vec::new();
    let mut leaked = Vec::new();
    for (name, schema) in &all {
        for every in [false, true] {
            if answer(name, schema, false, every).contains(CANARY) {
                reached.push(format!("{name}/{every}"));
                if answer(name, schema, true, every).contains(CANARY) {
                    leaked.push(format!("{name}/{every}"));
                }
            }
        }
    }
    eprintln!(
        "SWEEP {} tools, reached {}: {reached:?}",
        all.len(),
        reached.len()
    );
    // the sweep is not vacuous: without the rule these tools show the value
    for must in ["get", "aikoql"] {
        assert!(
            reached.iter().any(|t| t.starts_with(&format!("{must}/"))),
            "{must} not reached: {reached:?}"
        );
    }
    assert!(
        leaked.is_empty(),
        "hidden value answered by {leaked:?} (reached: {reached:?})"
    );
}

#[test]
fn a_job_answers_only_the_subject_that_submitted_it() {
    let (k, _, _) = store(false);
    let alice = json!({"subject": "alice", "roles": ["admin"], "type_name": "Person",
                       "properties": {"name": "Ann"}, "k": 2});
    let job = crate::tools::constraints::tool_predict(&k, &alice).unwrap()["job_id"].clone();
    let status = |who: J| {
        let mut a = who;
        a["job_id"] = job.clone();
        crate::tools::constraints::tool_job_status(&k, &a)
    };
    let mut done = J::Null;
    for _ in 0..500 {
        done = status(json!({"subject": "alice", "roles": ["admin"]})).unwrap();
        if done["status"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(done["status"], "completed", "{done}");
    assert!(
        done.to_string().contains(CANARY),
        "alice's own view: {done}"
    );
    // another subject, or alice in another tenant, learns nothing of it
    for other in [
        json!({"subject": "bob", "roles": ["admin"]}),
        json!({"subject": "alice", "roles": ["admin"], "tenant": "acme"}),
    ] {
        let r = status(other.clone());
        assert_eq!(r, Err(format!("job {job} not found")), "{other}");
    }
}

// ---- deploy_policy: property rules ----

fn deploy(k: &Kernel, extra: J) -> Result<J, String> {
    let mut args = json!({"subject": "root", "roles": ["admin"], "name": "p",
        "effect": "deny", "principal": "bob", "action": "read", "resource_type": "Person"});
    for (n, v) in extra.as_object().unwrap() {
        args[n] = v.clone();
    }
    crate::tools::deployment::tool_deploy_policy(k, &args)
}

fn bob_get(k: &Kernel, koid: &str) -> J {
    crate::tools::knowledge::tool_get(
        k,
        &json!({"subject": "bob", "roles": ["admin"], "koid": koid}),
    )
    .unwrap()
}

#[test]
fn deploy_policy_hides_the_named_or_all_but_the_excepted_properties() {
    let (k, koid, _) = store(false);
    assert!(bob_get(&k, &koid[0]).to_string().contains(CANARY));
    let r = deploy(&k, json!({"name": "hide-ssn", "properties": ["ssn"]})).unwrap();
    assert_eq!(r["properties"], json!(["ssn"]), "{r}");
    let seen = bob_get(&k, &koid[0]).to_string();
    assert!(!seen.contains(CANARY) && seen.contains("Ann"), "{seen}");

    let (k, koid, _) = store(false);
    deploy(
        &k,
        json!({"name": "only-name", "except_properties": ["name"]}),
    )
    .unwrap();
    let seen = bob_get(&k, &koid[0]).to_string();
    assert!(!seen.contains(CANARY) && seen.contains("Ann"), "{seen}");
}

#[test]
fn deploy_policy_refuses_a_property_rule_it_could_not_enforce_as_written() {
    let (k, _, _) = store(false);
    for (extra, why) in [
        (
            json!({"properties": ["ssn"], "except_properties": ["name"]}),
            "not both",
        ),
        (
            json!({"properties": ["ssn"], "effect": "allow"}),
            "only a deny",
        ),
        (
            json!({"properties": ["ssn"], "action": "write"}),
            "only on read",
        ),
        (json!({"properties": []}), "a non-empty list"),
        (json!({"properties": [""]}), "a non-empty list"),
        (json!({"properties": [7]}), "a non-empty list"),
        (json!({"properties": "ssn"}), "a non-empty list"),
        (json!({"except_properties": {}}), "a non-empty list"),
    ] {
        let r = deploy(&k, extra.clone());
        assert!(matches!(&r, Err(e) if e.contains(why)), "{extra}: {r:?}");
    }
    // nothing was stored by the refusals
    let stored = k
        .scan_by_type(&Subject::with_roles("root", &["admin"]), "aikoql:policy")
        .unwrap();
    assert!(stored.is_empty(), "{stored:?}");
}

#[test]
fn the_audit_line_says_an_answer_was_masked_and_never_what() {
    let (k, koid, db) = store(true);
    let mut session = McpSession {
        agent_id: "bob".into(),
        roles: vec!["admin".into()],
        trust_mode: TrustMode::Tcp,
        ..Default::default()
    };
    let txns: crate::tools::TxnRegistry = crate::Mutex::new(crate::HashMap::new());
    let args = inject_session_forced(&json!({"koid": koid[0]}), &session);
    crate::tool_registry::call_tool(&k, "get", &args, &db, &mut session, None, &txns).unwrap();
    let audit = std::fs::read_to_string(crate::audit::audit_log_path(&db)).unwrap();
    let _ = std::fs::remove_dir_all(std::path::Path::new(&db).parent().unwrap());
    let line = audit.lines().last().unwrap();
    assert!(line.contains("masked=1"), "{line}");
    assert!(!line.contains("ssn") && !line.contains(CANARY), "{line}");
}

#[test]
fn studio_detail_marks_what_a_policy_hides_from_the_reader() {
    let (k, koid, _) = store(true);
    let bob = Subject::with_roles("bob", &["admin"]);
    let path = format!("/api/graph?koid={}&detail=1", koid[0]);
    let out: J = serde_json::from_str(&crate::http::graph_api(&k, &path, &bob).unwrap()).unwrap();
    let node = out["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["koid"] == koid[0].as_str())
        .unwrap()
        .clone();
    assert_eq!(
        node["hidden_by_policy"],
        json!({"names": ["ssn"]}),
        "{node}"
    );
    assert!(!out.to_string().contains(CANARY), "{out}");
    // a reader the rule does not bind sees no marker
    let root = Subject::with_roles("root", &["owner"]);
    let out = crate::http::graph_api(&k, &path, &root).unwrap();
    assert!(!out.contains("hidden_by_policy"), "{out}");
}

#[test]
fn redeploying_a_name_never_reports_a_rule_that_is_not_in_force() {
    let (k, koid, _) = store(false);
    deploy(&k, json!({"name": "hide-ssn", "properties": ["ssn"]})).unwrap();
    // the same name with another list: refused, not silently ignored
    let r = deploy(&k, json!({"name": "hide-ssn", "properties": ["name"]}));
    assert!(
        matches!(&r, Err(e) if e.contains("already") && e.contains("hide-ssn")),
        "{r:?}"
    );
    let seen = bob_get(&k, &koid[0]).to_string();
    assert!(seen.contains("Ann") && !seen.contains(CANARY), "{seen}");
    // the same definition again is the same policy
    let again = deploy(&k, json!({"name": "hide-ssn", "properties": ["ssn"]})).unwrap();
    assert_eq!(again["properties"], json!(["ssn"]), "{again}");
}

#[test]
fn a_forgotten_policy_name_is_refused_not_replayed() {
    let (k, _, _) = store(false);
    let r = deploy(&k, json!({"name": "hide-ssn", "properties": ["ssn"]})).unwrap();
    let id = aikoql_kernel::KOID::from_hex(r["koid"].as_str().unwrap()).unwrap();
    let root = Subject::with_roles("root", &["admin"]);
    k.forget(root, &id, aikoql_kernel::ForgetMode::Tombstone, None, None)
        .unwrap();
    let again = deploy(&k, json!({"name": "hide-ssn", "properties": ["ssn"]}));
    assert!(
        matches!(&again, Err(e) if e.contains("forgotten")),
        "{again:?}"
    );
    deploy(&k, json!({"name": "hide-ssn-2", "properties": ["ssn"]})).unwrap();
}

#[test]
fn only_the_submitter_may_approve_a_job() {
    let (k, _, _) = store(false);
    let alice = json!({"subject": "alice", "roles": ["admin"], "type_name": "Person",
                       "properties": {"name": "Ann"}});
    let job = crate::tools::constraints::tool_predict(&k, &alice).unwrap()["job_id"].clone();
    let approve = |who: J| {
        let mut a = who;
        a["job_id"] = job.clone();
        crate::tools::constraints::tool_approve_job(&k, &a)
    };
    let bob = approve(json!({"subject": "bob", "roles": ["admin"]}));
    assert_eq!(bob, Err(format!("job {job} not found")));
    // alice reaches the job (a predict job is not approvable: that is the refusal she gets)
    let own = approve(json!({"subject": "alice", "roles": ["admin"]}));
    assert!(
        matches!(&own, Err(e) if e.contains("not a reason job")),
        "{own:?}"
    );
}

#[test]
fn rest_and_studio_routes_hide_a_hidden_edge_and_value() {
    let (k, koid, _) = store(true);
    let bob = Subject::with_roles("bob", &["admin"]);
    // control: before the edge is hidden, the graph and a walk show it
    let path = format!("/api/graph?koid={}", koid[0]);
    let g: J = serde_json::from_str(&crate::http::graph_api(&k, &path, &bob).unwrap()).unwrap();
    assert_ne!(g["edges"], json!([]), "{g}");
    let t = crate::tools::knowledge::tool_traverse(
        &k,
        &json!({"subject": "bob", "roles": ["admin"], "koid": koid[0], "start": koid[0], "depth": 2}),
    )
    .unwrap();
    assert_ne!(t["hits"], json!([]), "{t}");
    // a second rule hides the `knows` edge as well
    let mut r = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        meta("aikoql:policy"),
    );
    for (key, v) in [
        ("name", "hide-knows"),
        ("effect", "deny"),
        ("principal", "admin"),
        ("action", "read"),
        ("resource_type", "Person"),
    ] {
        r.properties.insert(key.into(), Value::Text(v.into()));
    }
    r.properties.insert(
        "properties".into(),
        Value::List(vec![Value::Text("knows".into())]),
    );
    k.remember(r).unwrap();
    for id in &koid {
        for path in [
            format!("/api/graph?koid={id}&detail=1"),
            format!("/api/graph?koid={id}"),
            "/api/graph?type=Person".to_string(),
        ] {
            let out = crate::http::graph_api(&k, &path, &bob).unwrap();
            assert!(!out.contains(CANARY), "{path}: {out}");
            assert!(out.contains("Ann"), "{path}: the visible stays: {out}");
            let g: J = serde_json::from_str(&out).unwrap();
            assert_eq!(g["edges"], json!([]), "{path}: the hidden edge shows");
            for n in g["nodes"].as_array().unwrap() {
                let rels = n["relationships"].as_array().map_or(0, |r| r.len());
                assert_eq!(rels, 0, "{path}: {n}");
            }
        }
        let t = crate::tools::knowledge::tool_traverse(
            &k,
            &json!({"subject": "bob", "roles": ["admin"], "koid": id, "start": id, "depth": 2}),
        );
        let t = t.unwrap();
        assert_eq!(t["hits"], json!([]), "traverse from {id}: {t}");
    }
    let q = crate::http::aikoql_endpoint(
        &k,
        "MATCH Person RETURN *",
        &bob,
        None,
        &crate::OntologyRegistry::empty(),
        crate::semantic_query::Mode::Semantic,
    );
    let q = format!("{q:?}");
    assert!(q.contains("Ann") && !q.contains(CANARY), "{q}");
}

/// R68-07: a query answer says how many objects it read with properties hidden by policy, so
/// Studio can mark a partial answer; the count is per object read, the same whatever the objects
/// hold, and a reader no rule binds gets no marker.
#[test]
fn a_query_answer_says_how_many_objects_it_read_masked() {
    let (k, _, _) = store(true);
    let ask = |who: &Subject| -> J {
        serde_json::from_str(
            &crate::http::aikoql_endpoint(
                &k,
                "MATCH Person RETURN *",
                who,
                None,
                &crate::OntologyRegistry::empty(),
                crate::semantic_query::Mode::Semantic,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let bob = Subject::with_roles("bob", &["admin"]);
    let out = ask(&bob);
    assert_eq!(out["masked"], json!(2), "{out}");
    assert!(!out.to_string().contains(CANARY), "{out}");
    let root = Subject::with_roles("root", &["owner"]);
    assert!(ask(&root).get("masked").is_none());
    // an object without the hidden property counts alike
    let mut p = RememberRequest::create(Subject::with_roles("root", &["owner"]), meta("Person"));
    p.properties.insert("name".into(), Value::Text("Cy".into()));
    k.remember(p).unwrap();
    assert_eq!(ask(&bob)["masked"], json!(3));
}

#[test]
fn masked_recall_also_stays_masked_on_toon_size_fallback() {
    let (k, _, db) = store(true);
    let mut session = McpSession {
        agent_id: "bob".into(),
        roles: vec!["admin".into()],
        trust_mode: TrustMode::Tcp,
        ..Default::default()
    };
    let args = inject_session_forced(&json!({"query": "Ann", "fusion": "text"}), &session);
    let txns = Default::default();
    let result =
        crate::tool_registry::execute_tool(&k, "recall", &args, &db, &mut session, None, &txns)
            .unwrap();
    let crate::tool_registry::ToolOutput::Authorized(value) = result else {
        panic!("masked recall must succeed");
    };
    assert!(
        value["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{value}"
    );
    // Exercise the same encoder's fallback with a reduced cap, without adding a wire option.
    let rendered = crate::toon_output::render_with_limit(&value, 1);
    let metadata = &rendered["structuredContent"];
    assert_eq!(metadata["output_format"], "json");
    assert_eq!(metadata["fallback_reason"], "size_limit");
    let text = rendered["content"][0]["text"].as_str().unwrap();
    let fence = &metadata["fence"];
    let payload = text
        .strip_prefix(&format!("{} ", fence["open"].as_str().unwrap()))
        .unwrap()
        .strip_suffix(&format!(" {}", fence["close"].as_str().unwrap()))
        .unwrap();
    assert_eq!(payload, value.to_string());
    assert!(!rendered.to_string().contains(CANARY));
}
