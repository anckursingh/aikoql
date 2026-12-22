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

fn put_typed(k: &Kernel, ty: &str, label: &str, key: Value) {
    let mut req = RememberRequest::create(
        admin(),
        Metadata {
            type_name: ty.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("label".into(), Value::Text(label.into()));
    req.properties.insert("join_key".into(), key);
    k.remember(req).unwrap();
}

fn typed_pairs(k: &Kernel, kind: JoinKind) -> Vec<(String, Option<String>)> {
    let plan = IrPlan::new(vec![
        IrOp::Scan {
            type_name: "typed_orders".into(),
            subject: "root".into(),
            roles: vec!["admin".into()],
            tenant: None,
        },
        IrOp::Join {
            right_type: "typed_customers".into(),
            on_left: "join_key".into(),
            on_right: "join_key".into(),
            kind,
            also: vec![],
        },
    ]);
    let RowSet::Joined(rows) = Interpreter::execute(k, &plan).unwrap() else {
        panic!("expected joined rows");
    };
    let mut pairs: Vec<_> = rows
        .iter()
        .map(|(left, right)| {
            (
                text(left, "label"),
                right.as_ref().map(|r| text(r, "label")),
            )
        })
        .collect();
    pairs.sort();
    pairs
}

#[test]
fn canonical_integer_text_keys_join_without_broad_numeric_coercion() {
    let k = mk();
    for (label, key) in [
        ("canonical", Value::Text("10".into())),
        ("leading_zero", Value::Text("010".into())),
        ("space", Value::Text(" 10".into())),
        ("plus", Value::Text("+10".into())),
        ("overflow", Value::Text("9223372036854775808".into())),
        ("reverse", Value::Int(20)),
        ("float", Value::Float(3.0)),
        ("bool", Value::Bool(true)),
    ] {
        put_typed(&k, "typed_orders", label, key);
    }
    for (label, key) in [
        ("int10", Value::Int(10)),
        ("text20", Value::Text("20".into())),
        ("int3", Value::Int(3)),
        ("booltrue", Value::Bool(true)),
    ] {
        put_typed(&k, "typed_customers", label, key);
    }
    assert_eq!(
        typed_pairs(&k, JoinKind::Inner),
        vec![
            ("bool".into(), Some("booltrue".into())),
            ("canonical".into(), Some("int10".into())),
            ("reverse".into(), Some("text20".into())),
        ]
    );
}

#[test]
fn explicit_null_join_keys_never_match() {
    let k = mk();
    put_typed(&k, "typed_orders", "null-left", Value::Null);
    put_typed(&k, "typed_customers", "null-right", Value::Null);
    assert!(typed_pairs(&k, JoinKind::Inner).is_empty());
    assert_eq!(
        typed_pairs(&k, JoinKind::Left),
        vec![("null-left".into(), None)]
    );
}

#[test]
fn signed_integer_boundaries_and_noncanonical_spellings() {
    let k = mk();
    for (label, key) in [
        ("zero", Value::Text("0".into())),
        ("negative_zero", Value::Text("-0".into())),
        ("minus_one", Value::Text("-1".into())),
        ("min", Value::Text(i64::MIN.to_string())),
        ("max", Value::Text(i64::MAX.to_string())),
        ("negative_leading_zero", Value::Text("-01".into())),
        ("trailing_space", Value::Text("1 ".into())),
        (
            "positive_overflow",
            Value::Text("9223372036854775808".into()),
        ),
        (
            "negative_overflow",
            Value::Text("-9223372036854775809".into()),
        ),
    ] {
        put_typed(&k, "typed_orders", label, key);
    }
    for (label, key) in [
        ("int_zero", Value::Int(0)),
        ("int_minus_one", Value::Int(-1)),
        ("int_min", Value::Int(i64::MIN)),
        ("int_max", Value::Int(i64::MAX)),
        ("int_one", Value::Int(1)),
    ] {
        put_typed(&k, "typed_customers", label, key);
    }
    assert_eq!(
        typed_pairs(&k, JoinKind::Inner),
        vec![
            ("max".into(), Some("int_max".into())),
            ("min".into(), Some("int_min".into())),
            ("minus_one".into(), Some("int_minus_one".into())),
            ("zero".into(), Some("int_zero".into())),
        ]
    );
}

#[test]
fn missing_join_keys_never_match_null_or_each_other() {
    let k = mk();
    let mut left = RememberRequest::create(
        admin(),
        Metadata {
            type_name: "typed_orders".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    left.properties
        .insert("label".into(), Value::Text("missing-left".into()));
    k.remember(left).unwrap();
    let mut right = RememberRequest::create(
        admin(),
        Metadata {
            type_name: "typed_customers".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    right
        .properties
        .insert("label".into(), Value::Text("missing-right".into()));
    k.remember(right).unwrap();
    put_typed(&k, "typed_customers", "null-right", Value::Null);
    assert!(typed_pairs(&k, JoinKind::Inner).is_empty());
    assert_eq!(
        typed_pairs(&k, JoinKind::Left),
        vec![("missing-left".into(), None)]
    );
}

#[test]
fn noncanonical_and_long_text_keys_keep_exact_text_equality() {
    let k = mk();
    let long_digits = "123456789012345678901234567890";
    for (label, key) in [
        ("leading_zero", "010"),
        ("plus", "+10"),
        ("space", " 10"),
        ("negative_zero", "-0"),
        ("overflow", "9223372036854775808"),
        ("long_digits", long_digits),
    ] {
        put_typed(&k, "typed_orders", label, Value::Text(key.into()));
        put_typed(&k, "typed_customers", label, Value::Text(key.into()));
    }
    put_typed(&k, "typed_customers", "integer_ten", Value::Int(10));
    put_typed(&k, "typed_customers", "integer_zero", Value::Int(0));
    assert_eq!(
        typed_pairs(&k, JoinKind::Inner),
        vec![
            ("leading_zero".into(), Some("leading_zero".into())),
            ("long_digits".into(), Some("long_digits".into())),
            ("negative_zero".into(), Some("negative_zero".into())),
            ("overflow".into(), Some("overflow".into())),
            ("plus".into(), Some("plus".into())),
            ("space".into(), Some("space".into())),
        ]
    );
}
