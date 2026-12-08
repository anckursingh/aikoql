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
