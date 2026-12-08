//! Property-level read rules: a deployed Deny on `read` (or `*`) that names
//! `properties` hides those properties of the type; one that names
//! `except_properties` hides every other property. A rule only removes: it
//! never grants the object itself. The mask a subject gets depends on who
//! they are (name, roles and their parents), the object's tenant and its
//! type, never on what the object holds.

use aikoql_kernel::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn mk() -> Kernel {
    let clock = Arc::new(ManualClock::new(10_000));
    Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xC0FFEE).unwrap()
}

fn meta(t: &str, tenant: Option<&str>) -> Metadata {
    Metadata {
        type_name: t.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: vec![],
    }
}

fn admin() -> Subject {
    Subject::with_roles("root", &["admin"])
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn names(xs: &[&str]) -> Value {
    Value::List(xs.iter().map(|s| text(s)).collect())
}

/// A policy object as `deploy_policy` writes it, plus any extra keys.
fn policy(k: &Kernel, tenant: Option<&str>, fields: &[(&str, Value)]) {
    let mut req = RememberRequest::create(admin(), meta("aikoql:policy", tenant));
    req.properties
        .insert("name".into(), text(&format!("p{}", fields.len())));
    for (key, v) in fields {
        req.properties.insert((*key).into(), v.clone());
    }
    k.remember(req).unwrap();
}

fn deny(k: &Kernel, principal: &str, resource: &str, key: &str, props: &[&str]) {
    policy(
        k,
        None,
        &[
            ("effect", text("deny")),
            ("principal", text(principal)),
            ("action", text("read")),
            ("resource_type", text(resource)),
            (key, names(props)),
        ],
    );
}

fn role(k: &Kernel, name: &str, parents: &[&str]) {
    let mut req = RememberRequest::create(admin(), meta("aikoql:role", None));
    req.properties.insert("name".into(), text(name));
    req.properties.insert("parents".into(), names(parents));
    k.remember(req).unwrap();
}

fn person(k: &Kernel, owner: &Subject, tenant: Option<&str>, props: &[(&str, Value)]) -> KOID {
    let mut req = RememberRequest::create(owner.clone(), meta("person", tenant));
    for (key, v) in props {
        req.properties.insert((*key).into(), v.clone());
    }
    k.remember(req).unwrap().koid
}

fn set(xs: &[&str]) -> BTreeSet<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

#[test]
fn no_rule_is_an_empty_mask() {
    let k = mk();
    let m = k
        .property_mask(&Subject::new("bob"), None, "person")
        .unwrap();
    assert!(m.is_empty());
    assert!(!m.hides("ssn"));
}

#[test]
fn property_mask_depends_only_on_subject_tenant_and_type() {
    let k = mk();
    deny(&k, "analyst", "person", "properties", &["ssn"]);
    // objects with and without the property: the mask is the same for both,
    // and it exists before any object does
    let analyst = Subject::with_roles("ann", &["analyst"]);
    let before = k.property_mask(&analyst, None, "person").unwrap();
    person(
        &k,
        &admin(),
        None,
        &[("ssn", text("123")), ("name", text("a"))],
    );
    person(&k, &admin(), None, &[("name", text("b"))]);
    let after = k.property_mask(&analyst, None, "person").unwrap();
    assert_eq!(before, after);
    assert!(after.hides("ssn"));
    assert!(!after.hides("name"));
    assert_eq!(after.hidden, set(&["ssn"]));
    assert_eq!(after.only, None);
    // another type, another principal: nothing hidden
    assert!(k
        .property_mask(&analyst, None, "company")
        .unwrap()
        .is_empty());
    assert!(k
        .property_mask(&Subject::new("bob"), None, "person")
        .unwrap()
        .is_empty());
}

#[test]
fn property_names_match_exactly_as_queries_do() {
    let k = mk();
    deny(&k, "*", "person", "properties", &["ssn"]);
    let m = k
        .property_mask(&Subject::new("bob"), None, "person")
        .unwrap();
    assert!(m.hides("ssn"));
    // a query names `SSN` as a different property; so does the mask
    assert!(!m.hides("SSN"));
    assert!(!m.hides("ssn "));
}

#[test]
fn property_deny_beats_allow_and_inherits_through_roles() {
    let k = mk();
    role(&k, "senior", &[]);
    role(&k, "junior", &["senior"]);
    // the senior role may see only name and ssn; a junior also has `temp`,
    // which may not see ssn: what is left is name
    deny(
        &k,
        "senior",
        "person",
        "except_properties",
        &["name", "ssn"],
    );
    deny(&k, "temp", "person", "properties", &["ssn"]);
    let s = Subject::with_roles("jo", &["junior", "temp"]);
    let m = k.property_mask(&s, None, "person").unwrap();
    assert!(!m.hides("name"));
    assert!(m.hides("ssn"));
    assert!(m.hides("salary"), "outside the except list");
    // two except lists leave only what both allow
    deny(&k, "temp", "person", "except_properties", &["name", "city"]);
    let m = k.property_mask(&s, None, "person").unwrap();
    assert!(!m.hides("name"));
    assert!(m.hides("city"));
    // a deny binds the admin and the owner as well
    deny(&k, "admin", "person", "properties", &["pin"]);
    assert!(k
        .property_mask(&admin(), None, "person")
        .unwrap()
        .hides("pin"));
    // `*` as the type and `*` as the action
    policy(
        &k,
        None,
        &[
            ("effect", text("deny")),
            ("principal", text("bob")),
            ("action", text("*")),
            ("resource_type", text("*")),
            ("properties", names(&["secret"])),
        ],
    );
    let bob = Subject::new("bob");
    assert!(k
        .property_mask(&bob, None, "person")
        .unwrap()
        .hides("secret"));
    assert!(k
        .property_mask(&bob, None, "company")
        .unwrap()
        .hides("secret"));
}

#[test]
fn a_property_rule_is_not_an_object_deny() {
    let k = mk();
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let bob = Subject::new("bob");
    let id = person(&k, &bob, None, &[("name", text("b")), ("ssn", text("1"))]);
    // the owner still reads the object; only the property is hidden
    assert!(k.get(&bob, &id).is_ok());
    // and a property rule on write is no write deny either
    let mut up = RememberRequest::update(bob.clone(), id, meta("person", None));
    up.properties.insert("name".into(), text("c"));
    assert!(k.remember(up).is_ok());
}

#[test]
fn property_rule_never_grants_object_read() {
    let k = mk();
    let id = person(&k, &admin(), None, &[("name", text("a"))]);
    // an except list names what may be seen, but grants nothing
    deny(&k, "bob", "person", "except_properties", &["name"]);
    let bob = Subject::new("bob");
    assert!(k.get(&bob, &id).is_err(), "no ACL grants bob the object");
}

#[test]
fn malformed_property_rule_hides_every_property_of_its_type() {
    fn base(extra: (&'static str, Value)) -> Vec<(&'static str, Value)> {
        vec![
            ("effect", text("deny")),
            ("principal", text("bob")),
            ("action", text("read")),
            ("resource_type", text("person")),
            extra,
        ]
    }
    let bob = Subject::new("bob");
    // each of these was meant as a property rule and cannot be read as one
    let malformed: Vec<Vec<(&'static str, Value)>> = vec![
        base(("properties", text("ssn"))),
        base(("properties", Value::List(vec![]))),
        base(("properties", Value::List(vec![Value::Int(1)]))),
        base(("properties", names(&[""]))),
        base(("except_properties", Value::Map(BTreeMap::new()))),
        {
            let mut v = base(("properties", names(&["ssn"])));
            v.push(("except_properties", names(&["name"])));
            v
        },
        {
            let mut v = base(("properties", names(&["ssn"])));
            v[2] = ("action", text("write"));
            v
        },
        {
            let mut v = base(("properties", names(&["ssn"])));
            v[0] = ("effect", text("allow"));
            v
        },
    ];
    for (i, fields) in malformed.iter().enumerate() {
        let k = mk();
        policy(&k, None, fields);
        let m = k.property_mask(&bob, None, "person").unwrap();
        assert!(m.hides("name") && m.hides("ssn"), "case {i}: {m:?}");
        // and only for the principals and type it names
        assert!(
            k.property_mask(&bob, None, "company").unwrap().is_empty(),
            "case {i}"
        );
        assert!(
            k.property_mask(&Subject::new("eve"), None, "person")
                .unwrap()
                .is_empty(),
            "case {i}"
        );
    }
}

#[test]
fn a_tenant_policy_masks_only_its_tenant() {
    let k = mk();
    policy(
        &k,
        Some("acme"),
        &[
            ("effect", text("deny")),
            ("principal", text("*")),
            ("action", text("read")),
            ("resource_type", text("person")),
            ("properties", names(&["ssn"])),
        ],
    );
    let bob = Subject::new("bob");
    assert!(k
        .property_mask(&bob, Some("acme"), "person")
        .unwrap()
        .hides("ssn"));
    assert!(k
        .property_mask(&bob, Some("globex"), "person")
        .unwrap()
        .is_empty());
    assert!(k.property_mask(&bob, None, "person").unwrap().is_empty());
}

#[test]
fn roles_and_policies_are_never_masked() {
    let k = mk();
    deny(&k, "*", "*", "properties", &["name"]);
    let m = k.property_mask(&admin(), None, "aikoql:policy").unwrap();
    assert!(
        m.is_empty(),
        "an admin must always see the policy that binds them"
    );
    assert!(k
        .property_mask(&admin(), None, "aikoql:role")
        .unwrap()
        .is_empty());
}

#[test]
fn forgetting_the_policy_lifts_the_mask() {
    let k = mk();
    let mut req = RememberRequest::create(admin(), meta("aikoql:policy", None));
    for (key, v) in [
        ("name", text("p")),
        ("effect", text("deny")),
        ("principal", text("bob")),
        ("action", text("read")),
        ("resource_type", text("person")),
        ("properties", names(&["ssn"])),
    ] {
        req.properties.insert(key.into(), v);
    }
    let p = k.remember(req).unwrap().koid;
    let bob = Subject::new("bob");
    assert!(k.property_mask(&bob, None, "person").unwrap().hides("ssn"));
    k.forget(admin(), &p, ForgetMode::Tombstone, None, None)
        .unwrap();
    assert!(k.property_mask(&bob, None, "person").unwrap().is_empty());
}
