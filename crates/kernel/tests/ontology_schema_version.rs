//! An ontology's `schema_version`: absent means 1. A server reads a newer version's known sections,
//! but refuses to write an ontology whose incoming or stored version is newer than it knows.
//!
//! A newer server is simulated by a kernel told it knows version 2. It writes to a store that is
//! then reopened by a kernel with this binary's default.

use aikoql_kernel::knowledge::governance::Publication;
use aikoql_kernel::knowledge::ontology::{ONTOLOGY_TYPE, SCHEMA_VERSION};
use aikoql_kernel::storage::store::MemoryEngine;
use aikoql_kernel::*;
use std::sync::Arc;

const CANARY: &str = "canary-41c7-stored-text";

fn ctx() -> KnowledgeContext {
    KnowledgeContext::new(Subject::with_roles("alice", &["admin"]))
}

fn meta(type_name: &str) -> Metadata {
    Metadata {
        type_name: type_name.into(),
        tenant: None,
        schema_version: 1,
        tags: vec![],
    }
}

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

/// A valid stored ontology in the encoder's form; `version` is the `schema_version` value, or `None` to leave it out.
fn ontology(version: Option<Value>, class: &str) -> PropertyMap {
    let mut m = PropertyMap::new();
    m.insert("namespace".into(), t("ns"));
    m.insert("version".into(), t("1.0"));
    let class = [("name", t(class)), ("description", t(CANARY))];
    m.insert(
        "classes".into(),
        Value::List(vec![Value::Map(
            class.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        )]),
    );
    // the encoder always writes these lists, so a stored map in its form has them
    for list in ["relationships", "property_defs", "mappings"] {
        m.insert(list.into(), Value::List(vec![]));
    }
    if let Some(v) = version {
        m.insert("schema_version".into(), v);
    }
    m
}

// ---------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------

#[test]
fn an_absent_schema_version_reads_as_one_and_stays_absent() {
    assert_eq!(SCHEMA_VERSION, 1);
    let stored = ontology(None, "Account");
    let def = OntologyDef::from_property_map(&stored).unwrap();
    assert_eq!(def.schema_version, None);
    assert_eq!(def.effective_schema_version(), 1);
    assert_eq!(
        def.to_property_map(),
        stored,
        "an absent version is never written"
    );
    assert!(def.extra.is_empty());

    let one = ontology(Some(Value::Int(1)), "Account");
    let def = OntologyDef::from_property_map(&one).unwrap();
    assert_eq!(def.schema_version, Some(1));
    assert_eq!(
        def.to_property_map(),
        one,
        "a stored version is written back as stored"
    );
    assert!(def.extra.is_empty(), "schema_version is a known key");
}

#[test]
fn a_newer_schema_still_reads_its_known_sections() {
    let mut stored = ontology(Some(Value::Int(2)), "Account");
    let section = Value::List(vec![Value::Map(
        [("name".to_string(), t("revenue"))].into_iter().collect(),
    )]);
    stored.insert("future_section".into(), section.clone());
    let def = OntologyDef::from_property_map(&stored).unwrap();
    assert_eq!(def.schema_version, Some(2));
    assert_eq!(def.effective_schema_version(), 2);
    assert!(def.classes.contains_key("Account"));
    assert_eq!(def.extra.get("future_section"), Some(&section));
    assert_eq!(def.to_property_map(), stored);
    let reg = OntologyRegistry::new(def).unwrap();
    assert!(reg.resolve_class("Account").is_some());
}

/// Every stored `schema_version` that is not a positive integer, with what it must never echo.
fn malformed() -> Vec<(Value, &'static str)> {
    vec![
        (Value::Int(0), CANARY), // "0" is part of the code itself
        (Value::Int(-7_777_777), "7777777"),
        (Value::Int(u32::MAX as i64 + 9_999), "4294977294"),
        (Value::Float(2.0), "2.0"),
        (t(CANARY), CANARY),
        (Value::Null, "null"),
        (Value::Bool(true), "true"),
        (Value::List(vec![Value::Int(2)]), "[2"),
    ]
}

#[test]
fn a_malformed_schema_version_is_refused_by_code() {
    for (v, echo) in malformed() {
        let stored = ontology(Some(v.clone()), "Account");
        let e = OntologyDef::from_property_map(&stored).expect_err(&format!("{v:?}"));
        let msg = e.to_string();
        assert!(msg.contains("ONT-CODEC-002"), "{v:?}: {msg}");
        assert!(msg.contains("schema_version"), "{v:?}: {msg}");
        assert!(
            !msg.contains(echo) && !msg.contains(CANARY),
            "{v:?} echoed: {msg}"
        );
    }
}

// ---------------------------------------------------------------------------
// The write gate, on every kernel write path
// ---------------------------------------------------------------------------

struct Seeded {
    store: Arc<MemoryEngine>,
    clock: Arc<ManualClock>,
    /// A version-2 ontology.
    newer: KOID,
    /// A version-1 ontology.
    current: KOID,
}

/// Publishes `props` as the next version of `koid`, or as a new ontology.
fn publish(
    k: &Kernel,
    koid: Option<KOID>,
    props: PropertyMap,
) -> KResult<knowledge::governance::Published> {
    let expected = koid.map_or(0, |id| k.get(ctx(), &id).map_or(0, |h| h.version));
    k.publish_ontology(Publication::direct(
        ctx(),
        koid,
        expected,
        meta(ONTOLOGY_TYPE),
        props,
    ))
}

/// A store in which a newer server wrote one version-2 and one version-1 ontology.
fn seeded() -> Seeded {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(store.clone(), clock.clone(), 0xC0FFEE)
        .unwrap()
        .with_known_ontology_schema(2);
    let newer = publish(&k, None, ontology(Some(Value::Int(2)), "Account"))
        .unwrap()
        .koid;
    let current = publish(&k, None, ontology(None, "Device")).unwrap().koid;
    drop(k);
    Seeded {
        store,
        clock,
        newer,
        current,
    }
}

/// This binary, opened on the seeded store.
fn reopen(s: &Seeded) -> Kernel {
    Kernel::open(s.store.clone(), s.clock.clone(), 0xC0FFEE).unwrap()
}

/// One ontology's head: what a refusal must leave unchanged.
type Head = (KOID, u64, PropertyMap, Metadata, LifecycleState);

fn ontology_heads(k: &Kernel) -> Vec<Head> {
    let subj = Subject::with_roles("alice", &["admin"]);
    let mut v: Vec<_> = k
        .scan_by_type(&subj, ONTOLOGY_TYPE)
        .unwrap()
        .into_iter()
        .map(|ko| {
            (
                ko.koid,
                ko.version,
                ko.properties,
                ko.metadata,
                ko.lifecycle.state,
            )
        })
        .collect();
    v.sort_by_key(|h| h.0);
    v
}

fn refused<T: std::fmt::Debug>(what: &str, code: &str, r: KResult<T>) {
    let msg = r.expect_err(what).to_string();
    assert!(msg.contains(code), "{what}: {msg}");
    assert!(
        !msg.contains(CANARY),
        "{what}: the refusal echoed stored text: {msg}"
    );
}

fn ev() -> Evidence {
    Evidence::new("doc/ontology-review.md", EvidenceMethod::DocExtraction)
}

#[test]
fn old_codec_refuses_newer_schema() {
    let s = seeded();
    let k = reopen(&s);
    let before = ontology_heads(&k);
    assert_eq!(before.len(), 2);
    let v2 = || ontology(Some(Value::Int(2)), "Account");
    let v1 = || ontology(None, "Account");
    type Write<'a> = Box<dyn Fn() -> KResult<()> + 'a>;
    let paths: Vec<(&str, Write)> = vec![
        (
            "remember: create a newer ontology",
            Box::new(|| {
                let mut r = RememberRequest::create(ctx(), meta(ONTOLOGY_TYPE));
                r.properties = v2();
                k.remember(r).map(drop)
            }),
        ),
        (
            "remember: update a current ontology to a newer one",
            Box::new(|| {
                let mut r = RememberRequest::update(ctx(), s.current, meta(ONTOLOGY_TYPE));
                r.properties = v2();
                k.remember(r).map(drop)
            }),
        ),
        (
            "remember: overwrite a newer ontology",
            Box::new(|| {
                let mut r = RememberRequest::update(ctx(), s.newer, meta(ONTOLOGY_TYPE));
                r.properties = v1();
                k.remember(r).map(drop)
            }),
        ),
        (
            "remember: change a newer ontology's type",
            Box::new(|| {
                let mut r = RememberRequest::update(ctx(), s.newer, meta("note"));
                r.properties = v2();
                k.remember(r).map(drop)
            }),
        ),
        (
            "publish: create a newer ontology",
            Box::new(|| publish(&k, None, v2()).map(drop)),
        ),
        (
            "publish: update a current ontology to a newer one",
            Box::new(|| publish(&k, Some(s.current), v2()).map(drop)),
        ),
        (
            "publish: overwrite a newer ontology",
            Box::new(|| publish(&k, Some(s.newer), v1()).map(drop)),
        ),
        (
            "transact: create a newer ontology",
            Box::new(|| {
                let mut r = RememberRequest::create(ctx(), meta(ONTOLOGY_TYPE));
                r.properties = v2();
                k.transact(vec![TransactionOp::new(ctx(), r)]).map(drop)
            }),
        ),
        (
            "transact: overwrite a newer ontology",
            Box::new(|| {
                let mut ok = RememberRequest::create(ctx(), meta("note"));
                ok.properties.insert("n".into(), Value::Int(1));
                let mut r = RememberRequest::update(ctx(), s.newer, meta(ONTOLOGY_TYPE));
                r.properties = v1();
                k.transact(vec![
                    TransactionOp::new(ctx(), ok),
                    TransactionOp::new(ctx(), r),
                ])
                .map(drop)
            }),
        ),
        (
            "supersede a newer ontology",
            Box::new(|| {
                let mut sup = SupersedeRequest::new(ctx(), s.newer, ONTOLOGY_TYPE);
                sup.properties = v1();
                sup.evidence = vec![ev()];
                k.supersede(sup).map(drop)
            }),
        ),
        (
            "merge a newer ontology",
            Box::new(|| {
                let mut m = MergeRequest::new(ctx(), ONTOLOGY_TYPE, vec![s.current, s.newer]);
                m.strategy = MergeStrategy::Manual;
                m.properties = Some(v1());
                m.evidence = vec![ev()];
                k.merge(m).map(drop)
            }),
        ),
    ];
    for (what, write) in &paths {
        refused(what, "ONT-CODEC-001", write());
        assert_eq!(
            ontology_heads(&k),
            before,
            "{what}: a refused write changed an ontology"
        );
    }
    let notes = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), "note")
        .unwrap();
    assert!(
        notes.is_empty(),
        "a refused transaction committed part of its batch"
    );

    // The same store stays writable where nothing newer is involved.
    publish(&k, Some(s.current), ontology(Some(Value::Int(1)), "Device"))
        .expect("a current ontology is still writable");
    // A newer ontology published again with identical properties loses nothing.
    let head = k.get(ctx(), &s.newer).unwrap();
    publish(&k, Some(s.newer), head.properties.clone())
        .expect("identical properties are not a rewrite");
}

#[test]
fn a_malformed_schema_version_is_refused_on_write() {
    let k = reopen(&seeded());
    let before = ontology_heads(&k);
    for (v, echo) in malformed() {
        let mut r = RememberRequest::create(ctx(), meta(ONTOLOGY_TYPE));
        r.properties = ontology(Some(v.clone()), "Account");
        let msg = k.remember(r).expect_err(&format!("{v:?}")).to_string();
        assert!(msg.contains("ONT-CODEC-002"), "{v:?}: {msg}");
        assert!(
            !msg.contains(echo) && !msg.contains(CANARY),
            "{v:?} echoed: {msg}"
        );
    }
    assert_eq!(ontology_heads(&k), before);
    // Other types may use the key freely: the gate applies to ontologies only.
    let mut r = RememberRequest::create(ctx(), meta("note"));
    r.properties.insert("schema_version".into(), Value::Int(0));
    k.remember(r).expect("not an ontology");
}
