//! A query may not name a property a rule hides from its subject: not to
//! filter, sort, group, aggregate, join or return it. Masking the rows alone
//! is not enough: an index on the property narrows the scan before any row
//! is masked, and a filter or an aggregate over it answers from the hidden
//! values. The refusal is decided on the plan's names, never on the data,
//! and it holds on every entry: execute, the cost optimizer (explain),
//! a physical plan handed in directly, and the streaming executor.

use aikoql_compiler::parser;
use aikoql_kernel::ir::{IrPlan, PhysicalPlan};
use aikoql_kernel::transaction::kernel::{RememberRequest, Subject};
use aikoql_kernel::*;
use aikoql_runtime::streaming::{
    execute_streaming, CancellationToken, IndexStrategy, StreamOptions,
};

use aikoql_runtime::{cbo, Interpreter, RowSet};
use std::sync::Arc;

fn mk() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap()
}

fn admin() -> Subject {
    Subject::with_roles("root", &["admin"])
}

fn meta(t: &str) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

/// A row bob may read; the rules below hide its ssn and salary from him.
fn row(k: &Kernel, t: &str, props: &[(&str, Value)]) -> KOID {
    let mut req = RememberRequest::create(admin(), meta(t));
    for (key, v) in props {
        req.properties.insert((*key).into(), v.clone());
    }
    req.security = Some(SecurityDescriptor {
        owner: "root".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.remember(req).unwrap().koid
}

fn hide(k: &Kernel, t: &str, props: &[&str]) {
    let mut req = RememberRequest::create(admin(), meta("aikoql:policy"));
    for (key, v) in [
        ("name", text(&format!("hide-{t}"))),
        ("effect", text("deny")),
        ("principal", text("bob")),
        ("action", text("read")),
        ("resource_type", text(t)),
    ] {
        req.properties.insert(key.into(), v);
    }
    req.properties.insert(
        "properties".into(),
        Value::List(props.iter().map(|p| text(p)).collect()),
    );
    k.remember(req).unwrap();
}

fn store() -> Kernel {
    let k = mk();
    for (i, (ssn, salary, dept)) in [("111", 100, "eng"), ("222", 200, "ops")]
        .into_iter()
        .enumerate()
    {
        row(
            &k,
            "Person",
            &[
                ("name", text(&format!("p{i}"))),
                ("ssn", text(ssn)),
                ("salary", Value::Int(salary)),
                ("dept", text(dept)),
            ],
        );
    }
    row(&k, "Dept", &[("id", text("eng")), ("code", text("E"))]);
    hide(&k, "Person", &["ssn", "salary"]);
    hide(&k, "Dept", &["code"]);
    k
}

fn bob_plan(q: &str) -> IrPlan {
    parser::compile_with_subject(q, "bob").unwrap()
}

fn refused(k: &Kernel, q: &str) {
    match Interpreter::execute(k, &bob_plan(q)) {
        Err(KError::PropertyDenied { subject, .. }) => assert_eq!(subject, "bob", "{q}"),
        other => panic!("{q}: {other:?}"),
    }
}

#[test]
fn metric_over_denied_property_is_refused() {
    let k = store();
    for agg in ["SUM", "AVG", "MIN", "MAX", "COUNT"] {
        refused(&k, &format!("MATCH Person GROUP BY {agg}(salary) RETURN *"));
        refused(
            &k,
            &format!("MATCH Person GROUP BY dept, {agg}(salary) RETURN *"),
        );
    }
    // counting rows and grouping by what bob may see stay open
    let rows = Interpreter::execute(
        &k,
        &bob_plan("MATCH Person GROUP BY dept, COUNT(*) RETURN *"),
    );
    assert!(rows.is_ok(), "{rows:?}");
}

#[test]
fn every_clause_that_names_a_hidden_property_is_refused() {
    let k = store();
    for q in [
        r#"MATCH Person WHERE ssn == "111" RETURN *"#,
        r#"MATCH Person WHERE name == "p0" OR ssn == "111" RETURN *"#,
        "MATCH Person WHERE salary > 150 RETURN *",
        "MATCH Person ORDER BY salary DESC RETURN name",
        "MATCH Person GROUP BY ssn, COUNT(*) RETURN *",
        "MATCH Person RETURN name, ssn",
        "MATCH Person JOIN Dept ON ssn == id RETURN *",
        "MATCH Person JOIN Dept ON dept == code RETURN *",
    ] {
        refused(&k, q);
    }
    // what bob may see still answers, masked
    let rows =
        Interpreter::execute(&k, &bob_plan("MATCH Person ORDER BY name ASC RETURN *")).unwrap();
    let RowSet::Objects(kos) = rows else {
        panic!("objects expected")
    };
    assert_eq!(kos.len(), 2);
    assert!(kos.iter().all(|ko| !ko.properties.contains_key("ssn")));
    assert!(Interpreter::execute(
        &k,
        &bob_plan("MATCH Person JOIN Dept ON dept == id RETURN *")
    )
    .is_ok());
}

#[test]
fn the_refusal_does_not_depend_on_the_data() {
    // a store where the guessed value exists and one where it does not
    let answer = |ssn: &str| {
        let k = mk();
        row(&k, "Person", &[("name", text("p")), ("ssn", text(ssn))]);
        hide(&k, "Person", &["ssn"]);
        format!(
            "{:?}",
            Interpreter::execute(&k, &bob_plan(r#"MATCH Person WHERE ssn == "111" RETURN *"#))
        )
    };
    assert_eq!(answer("111"), answer("999"));
}

#[test]
fn index_on_hidden_property_never_narrows_a_masked_query() {
    let k = store();
    k.catalog_create_index("by_ssn", "Person", &["ssn"])
        .unwrap();
    for (id, _v, ts, state) in k.scan_heads().unwrap() {
        if state == LifecycleState::Deleted {
            continue;
        }
        if let Some(ko) = k.raw_object_at(&id, ts).unwrap() {
            if ko.metadata.type_name == "Person" {
                for idx in k.property_indexes().unwrap() {
                    idx.upsert(id, &ko).unwrap();
                }
            }
        }
    }
    k.analyze("Person").unwrap();
    let plan = bob_plan(r#"MATCH Person WHERE ssn == "111" RETURN *"#);
    // the optimizer (and so explain) refuses before it costs or picks the index
    assert!(matches!(
        cbo::cost_optimize(&k, &plan),
        Err(KError::PropertyDenied { .. })
    ));
    // a physical plan handed in directly, and the streaming executor
    let physical = PhysicalPlan::from_ops(plan.operators.clone());
    assert!(matches!(
        Interpreter::execute_physical(&k, &physical),
        Err(KError::PropertyDenied { .. })
    ));
    assert!(matches!(
        execute_streaming(
            &k,
            &physical,
            &StreamOptions {
                batch_size: 16,
                cancel: CancellationToken::new(),
                index_strategy: IndexStrategy::Scan,
            }
        )
        .map(|_| ()),
        Err(KError::PropertyDenied { .. })
    ));
}

#[test]
fn a_subject_without_rules_is_not_slowed_or_changed() {
    let k = store();
    let plan =
        parser::compile_with_subject(r#"MATCH Person WHERE ssn == "111" RETURN *"#, "eve").unwrap();
    // eve has no rule: the plan runs (she reads nothing: no ACL grants her)
    let rows = Interpreter::execute(&k, &plan).unwrap();
    assert_eq!(rows.object_count(), 0);
}

#[test]
fn a_traversal_does_not_follow_a_hidden_edge() {
    let k = mk();
    let company = row(&k, "Company", &[("name", text("Acme"))]);
    let mut p = RememberRequest::create(admin(), meta("Person"));
    p.properties.insert("name".into(), text("p"));
    p.relationships = vec![RelationshipRef {
        rel_type: "employer".into(),
        target: company,
        direction: Direction::Outbound,
    }];
    p.security = Some(SecurityDescriptor {
        owner: "root".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.remember(p).unwrap();
    let q = r#"MATCH Person WHERE name == "p" TRAVERSE employer DEPTH 1 RETURN *"#;
    let reached = |k: &Kernel| match Interpreter::execute(k, &bob_plan(q)).unwrap() {
        RowSet::Traversal(e) => e.len(),
        other => panic!("{other:?}"),
    };
    assert_eq!(reached(&k), 1, "the edge is visible without a rule");
    hide(&k, "Person", &["employer"]);
    assert_eq!(reached(&k), 0);
}

#[test]
fn masked_queries_do_not_depend_on_hidden_values() {
    // two stores alike in all bob may see; their hidden ssn and salary differ
    let build = |ssn: &[&str; 2], salary: [i64; 2]| {
        let k = mk();
        for i in 0..2 {
            row(
                &k,
                "Person",
                &[
                    ("name", text(&format!("p{i}"))),
                    ("ssn", text(ssn[i])),
                    ("salary", Value::Int(salary[i])),
                    ("dept", text(if i == 0 { "eng" } else { "ops" })),
                ],
            );
        }
        row(&k, "Dept", &[("id", text("eng")), ("code", text("E"))]);
        hide(&k, "Person", &["ssn", "salary"]);
        hide(&k, "Dept", &["code"]);
        k
    };
    let a = build(&["111", "222"], [100, 200]);
    let b = build(&["a far longer hidden value", "9"], [-7, 1_000_000]);
    for q in [
        "MATCH Person RETURN *",
        "MATCH Person ORDER BY name DESC RETURN *",
        r#"MATCH Person WHERE dept == "eng" RETURN *"#,
        "MATCH Person GROUP BY dept, COUNT(*) RETURN *",
        "MATCH Person JOIN Dept ON dept == id RETURN *",
        "MATCH Person ORDER BY salary DESC RETURN name",
        r#"MATCH Person WHERE ssn == "111" RETURN *"#,
    ] {
        let answer = |k: &Kernel| format!("{:?}", Interpreter::execute(k, &bob_plan(q)));
        let (x, y) = (answer(&a), answer(&b));
        assert!(
            !x.contains("\"111\"") && !x.contains("Int(100)"),
            "{q}: {x}"
        );
        assert!(
            x.contains("Ok(") || x.contains("PropertyDenied"),
            "{q}: {x}"
        );
        assert_eq!(x, y, "{q}");
    }
}
