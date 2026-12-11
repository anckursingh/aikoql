//! A join whose right side is a class mapped to several sources: each source matches on its
//! own column, and a LEFT row is unmatched only when no source matches it.

use aikoql_kernel::ir::{IrOp, IrPlan, JoinKind, JoinSide};
use aikoql_kernel::transaction::kernel::Subject;
use aikoql_kernel::*;
use aikoql_runtime::{Interpreter, RowSet};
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

fn put(k: &Kernel, t: &str, props: &[(&str, &str)]) {
    let mut req = RememberRequest::create(
        admin(),
        Metadata {
            type_name: t.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in props {
        req.properties
            .insert((*key).into(), Value::Text((*v).into()));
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
    k.remember(req).unwrap();
}

/// Orders whose buyer is in crm, in shop, in both, or nowhere.
fn store() -> Kernel {
    let k = mk();
    put(
        &k,
        "crm_customers",
        &[("cust_id", "c1"), ("full_name", "Ann")],
    );
    put(
        &k,
        "crm_customers",
        &[("cust_id", "both"), ("full_name", "Crm twin")],
    );
    put(&k, "shop_clients", &[("client_no", "s2"), ("name", "Di")]);
    put(
        &k,
        "shop_clients",
        &[("client_no", "both"), ("name", "Shop twin")],
    );
    for (no, buyer) in [("o1", "c1"), ("o2", "s2"), ("o3", "c9"), ("o4", "both")] {
        put(&k, "crm_orders", &[("order_no", no), ("buyer", buyer)]);
    }
    k
}

fn plan(subject: &str, kind: JoinKind) -> IrPlan {
    IrPlan::new(vec![
        IrOp::Scan {
            type_name: "crm_orders".into(),
            subject: subject.into(),
            roles: vec![],
            tenant: None,
        },
        IrOp::Join {
            right_type: "crm_customers".into(),
            on_left: "buyer".into(),
            on_right: "cust_id".into(),
            kind,
            also: vec![JoinSide {
                right_type: "shop_clients".into(),
                on_right: "client_no".into(),
            }],
        },
    ])
}

fn text(ko: &KnowledgeObject, key: &str) -> String {
    match ko.properties.get(key) {
        Some(Value::Text(t)) => t.clone(),
        other => panic!("{key}: {other:?}"),
    }
}

/// (order, the right row's type) per output row.
fn pairs(k: &Kernel, kind: JoinKind) -> Vec<(String, Option<String>)> {
    match Interpreter::execute(k, &plan("root", kind)).unwrap() {
        RowSet::Joined(p) => p
            .into_iter()
            .map(|(l, r)| (text(&l, "order_no"), r.map(|r| r.metadata.type_name)))
            .collect(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_right_source_matches_on_its_own_column() {
    let k = store();
    let s = |x: &str| Some(x.to_string());
    assert_eq!(
        pairs(&k, JoinKind::Inner),
        vec![
            ("o1".to_string(), s("crm_customers")),
            ("o2".into(), s("shop_clients")),
            ("o4".into(), s("crm_customers")),
            ("o4".into(), s("shop_clients")),
        ]
    );
}

/// A LEFT row gets a null right side only when no source matches it: o2 matches shop but not
/// crm, and gets no null row; o3 matches nothing and gets exactly one.
#[test]
fn a_left_row_is_unmatched_only_when_no_source_matches() {
    let k = store();
    let s = |x: &str| Some(x.to_string());
    assert_eq!(
        pairs(&k, JoinKind::Left),
        vec![
            ("o1".to_string(), s("crm_customers")),
            ("o2".into(), s("shop_clients")),
            ("o3".into(), None),
            ("o4".into(), s("crm_customers")),
            ("o4".into(), s("shop_clients")),
        ]
    );
}

/// The masked-property check covers every right source: a column hidden in the second source
/// refuses the join as one hidden in the first does.
#[test]
fn a_hidden_column_in_any_right_source_refuses_the_join() {
    let k = store();
    let mut req = RememberRequest::create(
        admin(),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in [
        ("name", "hide-shop"),
        ("effect", "deny"),
        ("principal", "bob"),
        ("action", "read"),
        ("resource_type", "shop_clients"),
    ] {
        req.properties.insert(key.into(), Value::Text(v.into()));
    }
    req.properties.insert(
        "properties".into(),
        Value::List(vec![Value::Text("client_no".into())]),
    );
    k.remember(req).unwrap();
    match Interpreter::execute(&k, &plan("bob", JoinKind::Left)) {
        Err(KError::PropertyDenied { type_name, .. }) => assert_eq!(type_name, "shop_clients"),
        other => panic!("{other:?}"),
    }
}
