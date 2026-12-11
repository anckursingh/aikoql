//! Relationships are identified by name and domain, so one name can be defined on several classes.
//!
//! Resolving a name for a class takes the definition on that class, else on its nearest ancestor,
//! else the one with no domain. Identical stored copies collapse; different definitions for one
//! name and domain are refused. Until older servers have the reader for it, a save refuses one
//! name on two domains.

use aikoql_kernel::knowledge::governance::Publication;
use aikoql_kernel::knowledge::ontology::{discover_ontology, ONTOLOGY_TYPE};
use aikoql_kernel::*;
use std::collections::BTreeMap;
use std::sync::Arc;

const CANARY: &str = "canary-5be1-stored-text";

fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn item(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

/// A relationship item; `domain` `None` leaves the key out.
fn rel(name: &str, domain: Option<&str>, range: &str) -> Value {
    let mut e = vec![("name", t(name)), ("range", t(range))];
    if let Some(d) = domain {
        e.push(("domain", t(d)));
    }
    item(&e)
}

/// A stored ontology with `classes` as (name, parent) and these relationship items.
fn stored(classes: &[(&str, Option<&str>)], rels: Vec<Value>) -> PropertyMap {
    let mut m = PropertyMap::new();
    m.insert("namespace".into(), t("ns"));
    m.insert("version".into(), t("1.0"));
    let cl = classes
        .iter()
        .map(|(n, p)| match p {
            Some(p) => item(&[("name", t(n)), ("parent", t(p))]),
            None => item(&[("name", t(n))]),
        })
        .collect();
    m.insert("classes".into(), Value::List(cl));
    m.insert("relationships".into(), Value::List(rels));
    m.insert("property_defs".into(), Value::List(vec![]));
    m.insert("mappings".into(), Value::List(vec![]));
    m
}

fn registry(m: &PropertyMap) -> OntologyRegistry {
    OntologyRegistry::new(OntologyDef::from_property_map(m).expect("decodes")).expect("valid")
}

fn range_of(r: &OntologyRegistry, class: &str, name: &str) -> Option<String> {
    r.resolve_relationship(class, name)
        .map(|rd| rd.range.clone().unwrap_or_default())
}

const DEVICE_INTEL: &[(&str, Option<&str>)] = &[
    ("Account", None),
    ("RiskDecision", None),
    ("DeviceActivity", None),
    ("Visit", None),
];

#[test]
fn same_relationship_name_on_two_domains_resolves_both() {
    let m = stored(
        DEVICE_INTEL,
        vec![
            rel("for_account", Some("RiskDecision"), "Account"),
            rel("for_account", Some("DeviceActivity"), "Account"),
            rel("for_device", Some("Visit"), "DeviceActivity"),
        ],
    );
    let def = OntologyDef::from_property_map(&m).unwrap();
    assert_eq!(def.relationships_named("for_account").count(), 2);
    let on = |d: &str| {
        def.relationship("for_account", Some(d))
            .map(|r| r.domain.clone())
    };
    assert_eq!(on("RiskDecision"), Some(Some("RiskDecision".into())));
    assert_eq!(on("DeviceActivity"), Some(Some("DeviceActivity".into())));
    let back = OntologyDef::from_property_map(&def.to_property_map()).unwrap();
    assert_eq!(back, def, "both are written back");
    let r = registry(&m);
    for d in ["RiskDecision", "DeviceActivity"] {
        let rd = r.resolve_relationship(d, "for_account").expect(d);
        assert_eq!(rd.domain.as_deref(), Some(d));
    }
    assert!(r.resolve_relationship("Visit", "for_account").is_none());
    assert!(r.resolve_relationship("Account", "for_account").is_none());
}

#[test]
fn subclass_relationship_overrides_parent_and_domainless_is_last() {
    let classes = [
        ("Person", None),
        ("Employee", Some("Person")),
        ("Manager", Some("Employee")),
        ("Dept", None),
        ("A", None),
        ("B", None),
        ("C", None),
    ];
    let m = stored(
        &classes,
        vec![
            rel("owns", None, "C"),
            rel("owns", Some("Employee"), "B"),
            rel("owns", Some("Person"), "A"),
        ],
    );
    let r = registry(&m);
    assert_eq!(range_of(&r, "Person", "owns").as_deref(), Some("A"));
    assert_eq!(range_of(&r, "Employee", "owns").as_deref(), Some("B"));
    assert_eq!(
        range_of(&r, "Manager", "owns").as_deref(),
        Some("B"),
        "nearest ancestor wins"
    );
    assert_eq!(
        range_of(&r, "Dept", "owns").as_deref(),
        Some("C"),
        "no domain matches last"
    );
    assert_eq!(range_of(&r, "NotAClass", "owns").as_deref(), Some("C"));
    assert_eq!(range_of(&r, "Manager", "missing"), None);
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn iters() -> u64 {
    std::env::var("AIKOQL_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
}

/// The definition resolution must find: walk up from `class`, then fall back to no domain.
fn brute_force<'a>(
    parents: &BTreeMap<String, Option<String>>,
    rels: &'a [(String, Option<String>, String)],
    class: &str,
    name: &str,
) -> Option<&'a str> {
    let find = |d: Option<&str>| {
        rels.iter()
            .find(|(n, dom, _)| n == name && dom.as_deref() == d)
            .map(|r| r.2.as_str())
    };
    let mut cur = Some(class.to_string());
    let mut steps = 0;
    while let Some(c) = cur {
        if let Some(hit) = find(Some(&c)) {
            return Some(hit);
        }
        steps += 1;
        assert!(steps <= parents.len() + 1, "the generator made a cycle");
        cur = parents.get(&c).cloned().flatten();
    }
    find(None)
}

#[test]
fn resolution_matches_a_brute_force_walk() {
    let names = ["owns", "uses", "for_account"];
    let (mut hits, mut misses, mut deep) = (0, 0, 0);
    for seed in 1..=iters() {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        // a forest: each class's parent is an earlier class, so there is no cycle
        let n = 1 + r.below(10) as usize;
        let mut parents: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut classes = Vec::new();
        for i in 0..n {
            let parent = (i > 0 && r.below(4) != 0).then(|| format!("K{}", r.below(i as u64)));
            parents.insert(format!("K{i}"), parent.clone());
            classes.push((format!("K{i}"), parent));
        }
        // one definition per (name, domain); each range a class, so the ontology is valid
        let mut rels: Vec<(String, Option<String>, String)> = Vec::new();
        for _ in 0..r.below(8) {
            let name = names[r.below(3) as usize].to_string();
            let domain = (r.below(4) != 0).then(|| format!("K{}", r.below(n as u64)));
            if !rels.iter().any(|(rn, rd, _)| *rn == name && *rd == domain) {
                rels.push((name, domain, format!("K{}", r.below(n as u64))));
            }
        }
        let class_refs: Vec<(&str, Option<&str>)> = classes
            .iter()
            .map(|(c, p)| (c.as_str(), p.as_deref()))
            .collect();
        let items = rels
            .iter()
            .map(|(n, d, rg)| rel(n, d.as_deref(), rg))
            .collect();
        let reg = registry(&stored(&class_refs, items));
        let probes = parents.keys().cloned().chain(["Ghost".to_string()]);
        for class in probes {
            let mut depth = 0;
            let mut c = parents.get(&class).cloned().flatten();
            while let Some(p) = c {
                depth += 1;
                c = parents.get(&p).cloned().flatten();
            }
            deep += (depth >= 3) as u32;
            for name in names {
                let want = brute_force(&parents, &rels, &class, name);
                let got = reg
                    .resolve_relationship(&class, name)
                    .and_then(|rd| rd.range.as_deref());
                assert_eq!(
                    got, want,
                    "seed {seed}: {class}.{name} in {classes:?} {rels:?}"
                );
                if want.is_some() {
                    hits += 1
                } else {
                    misses += 1
                }
            }
        }
    }
    assert!(
        hits > 0 && misses > 0 && deep > 0,
        "hits {hits} misses {misses} deep {deep}"
    );
}

#[test]
fn identical_relationships_collapse_and_conflicting_ones_are_refused() {
    let classes = [("A", None), ("B", None), ("C", None)];
    let a = rel("owns", Some("A"), "B");
    // identical copies collapse, in any order, to one definition written once
    let m = stored(
        &classes,
        vec![a.clone(), rel("owns", Some("B"), "C"), a.clone()],
    );
    let def = OntologyDef::from_property_map(&m).unwrap();
    assert_eq!(def.relationships_named("owns").count(), 2);
    let once = stored(&classes, vec![a.clone(), rel("owns", Some("B"), "C")]);
    assert_eq!(def.to_property_map(), once);
    let other_order = stored(
        &classes,
        vec![rel("owns", Some("B"), "C"), a.clone(), a.clone()],
    );
    assert_eq!(OntologyDef::from_property_map(&other_order).unwrap(), def);
    // a name with and without a domain is two definitions, not a duplicate
    assert!(OntologyDef::from_property_map(&stored(
        &classes,
        vec![a.clone(), rel("owns", None, "C")]
    ))
    .is_ok());

    // different definitions for one name and domain: refused, naming the code and not the values
    let Value::Map(mut differs_in_extra) = a.clone() else {
        unreachable!()
    };
    differs_in_extra.insert("x_note".into(), t(CANARY));
    for conflict in [rel("owns", Some("A"), "C"), Value::Map(differs_in_extra)] {
        let m = stored(&classes, vec![a.clone(), conflict.clone()]);
        let msg = OntologyDef::from_property_map(&m)
            .expect_err("conflict")
            .to_string();
        assert!(
            msg.contains("ONT-REL-002") && msg.contains("relationships"),
            "{msg}"
        );
        assert!(!msg.contains(CANARY), "{msg}");
    }
}

#[test]
fn relationships_encode_in_name_then_domain_order() {
    let classes = [("X", None), ("Y", None), ("Z", None)];
    let m = stored(
        &classes,
        vec![
            rel("b", Some("Y"), "X"),
            rel("a", Some("Z"), "X"),
            rel("a", None, "X"),
            rel("a", Some("X"), "X"),
        ],
    );
    let def = OntologyDef::from_property_map(&m).unwrap();
    let Some(Value::List(out)) = def.to_property_map().get("relationships").cloned() else {
        panic!("no relationships")
    };
    let order: Vec<(String, Option<String>)> = out
        .iter()
        .map(|v| match v {
            Value::Map(m) => (
                format!("{:?}", m["name"]),
                m.get("domain").map(|d| format!("{d:?}")),
            ),
            _ => panic!("{v:?}"),
        })
        .collect();
    let want = |n: &str, d: Option<&str>| (format!("{:?}", t(n)), d.map(|d| format!("{:?}", t(d))));
    assert_eq!(
        order,
        vec![
            want("a", None),
            want("a", Some("X")),
            want("a", Some("Z")),
            want("b", Some("Y"))
        ]
    );
}

// ---------------------------------------------------------------------------
// Saving
// ---------------------------------------------------------------------------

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

fn kernel() -> (Kernel, Arc<MemoryEngine>, Arc<ManualClock>) {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10_000));
    (
        Kernel::open(store.clone(), clock.clone(), 0xC0FFEE).unwrap(),
        store,
        clock,
    )
}

fn save(k: &Kernel, koid: Option<KOID>, props: PropertyMap) -> KResult<KOID> {
    let expected = koid.map_or(0, |id| k.get(ctx(), &id).unwrap().version);
    k.publish_ontology(Publication::direct(
        ctx(),
        koid,
        expected,
        meta(ONTOLOGY_TYPE),
        props,
    ))
    .map(|p| p.koid)
}

/// The stored content without the version number the server adds.
fn content(k: &Kernel, id: &KOID) -> PropertyMap {
    let mut p = k.get(ctx(), id).unwrap().properties;
    p.remove("semantic_version");
    p
}

#[test]
fn a_save_stores_one_name_on_two_domains() {
    let classes = [("Person", None), ("Dept", None), ("A", None)];
    let (k, store, clock) = kernel();
    let shared = [
        vec![
            rel("owns", Some("Person"), "A"),
            rel("owns", Some("Dept"), "A"),
        ],
        vec![rel("owns", Some("Person"), "A"), rel("owns", None, "A")],
    ];
    let mut id = None;
    for rels in &shared {
        let m = stored(&classes, rels.clone());
        let saved = save(&k, id, m.clone()).expect("one name on two domains is two relationships");
        assert_eq!(content(&k, &saved), m);
        id = Some(saved);
    }
    // two different definitions for one name on one domain stay refused
    let clash = vec![
        rel("owns", Some("Person"), "A"),
        rel("owns", Some("Person"), "Dept"),
    ];
    let msg = save(&k, id, stored(&classes, clash))
        .expect_err("one name, one domain, two ranges")
        .to_string();
    assert!(msg.contains("ONT-REL-002"), "{msg}");
    // the switch still holds a server that turns it off
    let off = Kernel::open(store, clock, 0xC0FFEE)
        .unwrap()
        .with_shared_relationship_names_writable(false);
    let msg = save(&off, None, stored(&classes, shared[0].clone()))
        .expect_err("switched off")
        .to_string();
    assert!(msg.contains("ONT-REL-001"), "{msg}");
}

#[test]
fn discovery_keeps_a_name_for_each_type_that_uses_it() {
    // The device-intel shape: two types each link `for_account` to accounts.
    let (k, _, _) = kernel();
    let acct = k
        .remember(RememberRequest::create(ctx(), meta("Account")))
        .unwrap()
        .koid;
    for ty in ["RiskDecision", "DeviceActivity"] {
        let mut r = RememberRequest::create(ctx(), meta(ty));
        r.relationships.push(RelationshipRef {
            rel_type: "for_account".into(),
            target: acct,
            direction: Direction::Outbound,
        });
        k.remember(r).unwrap();
    }
    let subj = Subject::with_roles("alice", &["admin"]);
    let kos: Vec<KnowledgeObject> = ["Account", "RiskDecision", "DeviceActivity"]
        .iter()
        .flat_map(|ty| k.scan_by_type(&subj, ty).unwrap())
        .collect();
    let def = discover_ontology(&kos);
    let domains: Vec<Option<String>> = def
        .relationships_named("for_account")
        .map(|r| r.domain.clone())
        .collect();
    assert_eq!(
        domains,
        [
            Some("DeviceActivity".to_string()),
            Some("RiskDecision".to_string())
        ],
        "each type that uses the name has it"
    );
    save(&k, None, def.to_property_map()).expect("discovery's ontology saves");
}

#[test]
fn write_time_checks_use_the_relationship_of_the_source_class() {
    let (k, _, _) = kernel();
    let classes = [
        ("Visit", None),
        ("Order", None),
        ("Account", None),
        ("Shop", None),
    ];
    let m = stored(
        &classes,
        vec![
            rel("for", Some("Visit"), "Account"),
            rel("for", Some("Order"), "Shop"),
        ],
    );
    k.register_ontology(registry(&m));
    let acct = k
        .remember(RememberRequest::create(ctx(), meta("Account")))
        .unwrap()
        .koid;
    let shop = k
        .remember(RememberRequest::create(ctx(), meta("Shop")))
        .unwrap()
        .koid;
    let edge = |ty: &str, target: KOID| {
        let mut r = RememberRequest::create(ctx(), meta(ty));
        r.referential_policy = ReferentialPolicy::Enforced;
        r.relationships.push(RelationshipRef {
            rel_type: "for".into(),
            target,
            direction: Direction::Outbound,
        });
        k.remember(r)
    };
    edge("Visit", acct).expect("a visit is for an account");
    edge("Order", shop).expect("an order is for a shop");
    let e = edge("Visit", shop)
        .expect_err("a visit is not for a shop")
        .to_string();
    assert!(e.contains("range mismatch"), "{e}");
    let e = edge("Account", shop)
        .expect_err("an account has no `for`")
        .to_string();
    assert!(e.contains("domain mismatch"), "{e}");
    // a transaction checks the same way
    let op = |ty: &str, target: KOID| {
        let mut r = RememberRequest::create(ctx(), meta(ty));
        r.referential_policy = ReferentialPolicy::Enforced;
        r.relationships.push(RelationshipRef {
            rel_type: "for".into(),
            target,
            direction: Direction::Outbound,
        });
        k.transact(vec![TransactionOp::new(ctx(), r)])
    };
    op("Order", shop).expect("an order is for a shop, in a transaction");
    let e = op("Visit", shop)
        .expect_err("a visit is not for a shop")
        .to_string();
    assert!(e.contains("range mismatch"), "{e}");
    let e = op("Account", shop)
        .expect_err("an account has no `for`")
        .to_string();
    assert!(e.contains("domain mismatch"), "{e}");
}
