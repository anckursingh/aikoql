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
    let bob = Subject::new("bob");
    let id = person(&k, &bob, None, &[("name", text("b")), ("ssn", text("1"))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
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

// ---------------------------------------------------------------------------
// Every read the kernel answers applies the mask
// ---------------------------------------------------------------------------

const CANARY: &str = "CANARY-7f3a";

/// bob may read the object (its ACL says so) but not its `ssn`.
fn readable_by_bob(k: &Kernel, props: &[(&str, Value)]) -> KOID {
    let mut req = RememberRequest::create(admin(), meta("person", None));
    for (key, v) in props {
        req.properties.insert((*key).into(), v.clone());
    }
    req.semantic = Some(SemanticBlock {
        embedding_model: Some("test".into()),
        embedding: Some(vec![1.0, 0.0, 0.0]),
        confidence: None,
        source: None,
        summary: Some(format!("summary of {CANARY}")),
    });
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

fn bob() -> Subject {
    Subject::new("bob")
}

fn assert_masked(api: &str, kos: &[KnowledgeObject]) {
    assert!(!kos.is_empty(), "{api}: returned nothing to check");
    for ko in kos {
        assert_eq!(
            ko.properties.get("name"),
            Some(&text("Alice")),
            "{api}: the visible property is kept"
        );
        assert!(!ko.properties.contains_key("ssn"), "{api}: {ko:?}");
        assert!(ko.semantic.is_none(), "{api}: derived text and vector go");
        assert!(!format!("{ko:?}").contains(CANARY), "{api}: {ko:?}");
    }
}

#[test]
fn every_public_read_api_masks() {
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let snap = k.snapshot_now();
    let now = k.clock_now();
    let koids = k.type_koids("person").unwrap();

    assert_masked("get", &[k.get(bob(), &id).unwrap()]);
    assert_masked("get_many", &k.get_many(bob(), &[id]).unwrap());
    assert_masked("get_at", &[k.get_at(bob(), &id, snap).unwrap()]);
    assert_masked(
        "get_as_of",
        &[k.get_as_of(bob(), &id, now).unwrap().unwrap()],
    );
    assert_masked(
        "get_as_of_journal",
        &[k.get_as_of_journal(bob(), &id, u64::MAX).unwrap().unwrap()],
    );
    let hist: Vec<KnowledgeObject> = k
        .history(bob(), &id)
        .unwrap()
        .into_iter()
        .map(|(_, ko)| ko)
        .collect();
    assert_masked("history", &hist);
    assert_masked("scan_by_type", &k.scan_by_type(&bob(), "person").unwrap());
    assert_masked(
        "scan_by_type_filtered",
        &k.scan_by_type_filtered(&bob(), "person", None).unwrap(),
    );
    assert_masked(
        "scan_by_type_temporal",
        &k.scan_by_type_temporal(&bob(), "person").unwrap(),
    );
    assert_masked(
        "scan_by_type_range",
        &k.scan_by_type_range(&bob(), "person", &koids).unwrap(),
    );
    assert_masked(
        "scan_by_type_range_at",
        &k.scan_by_type_range_at(&bob(), "person", &koids, snap)
            .unwrap(),
    );
    let hits = k
        .find_similar(SimilarityQuery::new(bob(), 5, Fusion::TextOnly).with_text("Alice"))
        .unwrap();
    let hits: Vec<KnowledgeObject> = hits.into_iter().map(|s| s.ko).collect();
    assert_masked("find_similar", &hits);
}

#[test]
fn an_unmasked_reader_still_sees_everything() {
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let ko = k.get(admin(), &id).unwrap();
    assert_eq!(ko.properties.get("ssn"), Some(&text(CANARY)));
    assert!(ko.semantic.is_some());
}

#[test]
fn eval_contradictions_compares_only_what_the_reader_may_see() {
    let k = mk();
    readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text("other"))]);
    let q = |s: Subject| EvalContradictionQuery {
        context: s.into(),
        type_name: "person".into(),
        property: "ssn".into(),
        similarity_threshold: 0.5,
        max_results: 10,
    };
    // unmasked, the two differ on ssn
    assert!(!k.eval_contradictions(q(admin())).unwrap().is_empty());
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let got = k.eval_contradictions(q(bob())).unwrap();
    assert!(got.is_empty(), "{got:?}");
}

#[test]
fn trace_withholds_the_payload_hash_of_a_masked_object() {
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    // a hash of the full payload would let a guess at ssn be checked
    let t = k.trace(bob(), &id).unwrap();
    assert!(!t.events.is_empty());
    // so would the chain hashes built on it, and a signature over them
    for e in &t.events {
        assert_eq!(e.payload_hash, [0u8; 32]);
        assert_eq!(e.audit_hash, [0u8; 32]);
        assert_eq!(e.prev_audit_hash, [0u8; 32]);
        assert!(e.signature.is_none() && e.audit_signature.is_none());
    }
    let t = k.trace(admin(), &id).unwrap();
    assert!(t.events.iter().all(|e| e.payload_hash != [0u8; 32]));
}

#[test]
fn masked_names_are_the_policy_names_not_per_object_presence() {
    let k = mk();
    let with = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    let without = readable_by_bob(&k, &[("name", text("Alice"))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let a = k.get(bob(), &with).unwrap();
    let b = k.get(bob(), &without).unwrap();
    // the two read back alike: whether the object had ssn is not shown
    assert_eq!(a.properties, b.properties);
    assert_eq!(a.semantic, b.semantic);
    assert_eq!(a.extensions, b.extensions);
}

#[test]
fn derived_summary_and_embedding_are_hidden_when_any_property_is() {
    let k = mk();
    // the object has no ssn at all; its summary could still quote one
    let id = readable_by_bob(&k, &[("name", text("Alice"))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    assert!(k.get(bob(), &id).unwrap().semantic.is_none());
    // with no rule for bob's type, the derived block stays
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice"))]);
    deny(&k, "bob", "company", "properties", &["ssn"]);
    assert!(k.get(bob(), &id).unwrap().semantic.is_some());
}

#[test]
fn historical_versions_are_masked_by_the_current_policy() {
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    let before = k.snapshot_now();
    let then = k.clock_now();
    // the rule comes after the version was written
    deny(&k, "bob", "person", "properties", &["ssn"]);
    assert_masked("get_at", &[k.get_at(bob(), &id, before).unwrap()]);
    assert_masked(
        "get_as_of",
        &[k.get_as_of(bob(), &id, then).unwrap().unwrap()],
    );
    let hist: Vec<KnowledgeObject> = k
        .history(bob(), &id)
        .unwrap()
        .into_iter()
        .map(|(_, ko)| ko)
        .collect();
    assert_masked("history", &hist);
}

#[test]
fn system_lists_are_masked_like_any_scan() {
    let k = mk();
    let mut req = RememberRequest::create(admin(), meta("aikoql:program", None));
    req.properties.insert("name".into(), text("Alice"));
    req.properties.insert("ssn".into(), text(CANARY));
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
    deny(&k, "bob", "aikoql:program", "properties", &["ssn"]);
    let got = k.list_programs(&bob()).unwrap();
    assert_eq!(got.len(), 1);
    assert!(!format!("{got:?}").contains(CANARY));
}

fn wait_done(k: &Kernel, job_id: u64) {
    let start = std::time::Instant::now();
    while k.job_status(job_id).unwrap() != JobStatus::Completed {
        assert!(
            start.elapsed().as_secs() < 10,
            "job {job_id} never completed"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn a_job_result_is_never_shared_across_subjects() {
    let k = mk();
    readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    // the same input from two subjects: two jobs, each answered as its own subject
    let a = k.infer(&admin(), "person", "Alice").unwrap();
    let b = k.infer(&bob(), "person", "Alice").unwrap();
    assert_ne!(a.job_id, b.job_id);
    wait_done(&k, a.job_id);
    wait_done(&k, b.job_id);
    assert!(format!("{:?}", k.infer_job_result(a.job_id).unwrap()).contains(CANARY));
    let got = k.infer_job_result(b.job_id).unwrap();
    assert_masked("infer", &got.into_iter().map(|s| s.ko).collect::<Vec<_>>());

    let target: PropertyMap = [("name".to_string(), text("Alice"))].into_iter().collect();
    let a = k.predict(&admin(), "person", &target, 3).unwrap();
    let b = k.predict(&bob(), "person", &target, 3).unwrap();
    assert_ne!(a.job_id, b.job_id);
    wait_done(&k, b.job_id);
    let merged = k.predict_job_result(b.job_id).unwrap();
    assert!(!format!("{merged:?}").contains(CANARY), "{merged:?}");
}

// ---------------------------------------------------------------------------
// Writes: what a reader cannot see, they cannot write, and cannot lose
// ---------------------------------------------------------------------------

/// bob may read and write the object, but not see its `ssn`.
fn writable_by_bob(k: &Kernel) -> KOID {
    let mut req = RememberRequest::create(admin(), meta("person", None));
    req.properties.insert("name".into(), text("Alice"));
    req.properties.insert("ssn".into(), text(CANARY));
    req.semantic = Some(SemanticBlock {
        embedding_model: Some("test".into()),
        embedding: Some(vec![1.0, 0.0, 0.0]),
        confidence: None,
        source: None,
        summary: Some("a summary".into()),
    });
    req.security = Some(SecurityDescriptor {
        owner: "root".into(),
        acl: [Action::Read, Action::Write]
            .into_iter()
            .map(|action| AclEntry {
                principal: "bob".into(),
                action,
                effect: Effect::Allow,
            })
            .collect(),
        classification: None,
    });
    let id = k.remember(req).unwrap().koid;
    deny(k, "bob", "person", "properties", &["ssn"]);
    id
}

#[test]
fn masked_write_preserves_hidden_properties() {
    let k = mk();
    let id = writable_by_bob(&k);
    // bob reads what he may see, changes it and writes it back
    let seen = k.get(bob(), &id).unwrap();
    let mut up = RememberRequest::update(bob(), id, seen.metadata.clone());
    up.properties = seen.properties.clone();
    up.properties.insert("name".into(), text("Alicia"));
    k.remember(up).unwrap();
    let now = k.get(admin(), &id).unwrap();
    assert_eq!(now.properties.get("name"), Some(&text("Alicia")));
    assert_eq!(now.properties.get("ssn"), Some(&text(CANARY)), "not lost");
    assert!(
        now.semantic.is_some(),
        "the derived block is not lost either"
    );
    // a property bob may see, he may also remove
    let mut up = RememberRequest::update(bob(), id, seen.metadata.clone());
    up.properties = PropertyMap::new();
    k.remember(up).unwrap();
    let now = k.get(admin(), &id).unwrap();
    assert_eq!(now.properties.get("name"), None);
    assert_eq!(now.properties.get("ssn"), Some(&text(CANARY)));
}

fn is_property_denied(r: KResult<impl std::fmt::Debug>, what: &str) {
    match r {
        Err(KError::PropertyDenied { ref properties, .. }) => {
            assert_eq!(properties, &vec!["ssn".to_string()], "{what}")
        }
        other => panic!("{what}: {other:?}"),
    }
}

fn with_ssn() -> PropertyMap {
    [
        ("name".to_string(), text("Bobby")),
        ("ssn".to_string(), text("guess")),
    ]
    .into_iter()
    .collect()
}

fn ev() -> Vec<Evidence> {
    vec![Evidence::new("seen", EvidenceMethod::AgentAnalysis)]
}

#[test]
fn read_denied_subject_cannot_write_the_property() {
    let k = mk();
    let id = writable_by_bob(&k);
    let before = k.get(admin(), &id).unwrap();

    let mut r = RememberRequest::create(bob(), meta("person", None));
    r.properties = with_ssn();
    is_property_denied(k.remember(r), "remember create");

    let mut r = RememberRequest::update(bob(), id, meta("person", None));
    r.properties = with_ssn();
    is_property_denied(k.remember(r), "remember update");

    let mut r = RememberRequest::create(bob(), meta("person", None));
    r.properties = with_ssn();
    is_property_denied(k.transact(vec![TransactionOp::new(bob(), r)]), "transact");

    let mut t = k.begin_transaction(bob(), "t1").unwrap();
    let mut r = RememberRequest::create(bob(), meta("person", None));
    r.properties = with_ssn();
    t.stage(r).unwrap();
    is_property_denied(t.commit(), "transaction commit");

    let mut r = DeriveRequest::new(bob(), "person");
    r.properties = with_ssn();
    r.sources = vec![id];
    is_property_denied(k.derive(r), "derive");

    let mut r = ObservationRequest::new(bob(), "person");
    r.properties = with_ssn();
    r.evidence = ev();
    is_property_denied(k.observe(r), "observe");

    let mut r = IngestRequest::new(bob(), "person");
    r.properties = with_ssn();
    r.evidence = ev();
    is_property_denied(k.ingest_observation(r), "ingest_observation");

    let mut r = AssertionRequest::new(bob(), "person");
    r.properties = with_ssn();
    r.authority = Some("owner".into());
    r.evidence = ev();
    is_property_denied(k.assert_knowledge(r), "assert_knowledge");

    let mut r = ContradictionRequest::new(bob(), id);
    r.counter_type = "person".into();
    r.counter_props = with_ssn();
    r.evidence = ev();
    is_property_denied(k.contradict(r), "contradict");

    let other = writable_by_bob(&k);
    let mut r = MergeRequest::new(bob(), "person", vec![id, other]);
    r.properties = Some(with_ssn());
    r.evidence = ev();
    is_property_denied(k.merge(r), "merge");

    let mut r = SplitRequest::new(bob(), id);
    r.b_properties = [("ssn".to_string(), text("guess"))].into_iter().collect();
    r.reason = "two people".into();
    is_property_denied(k.split(r).map(|_| ()), "split");

    // nothing was written along the way
    assert_eq!(k.get(admin(), &id).unwrap().version, before.version);

    let mut r = SupersedeRequest::new(bob(), id, "person");
    r.properties = with_ssn();
    r.evidence = ev();
    is_property_denied(k.supersede(r), "supersede");
}

#[test]
fn unique_conflict_on_a_hidden_property_reveals_nothing() {
    // the same write, against a store that holds the value and one that does
    // not: the answer cannot differ, or it would say whether the value exists
    let answer = |holds: bool| {
        let k = mk();
        k.register_schema(Schema::new("person", 1).unique(&["ssn"], UniquenessScope::Type))
            .unwrap();
        if holds {
            let mut r = RememberRequest::create(admin(), meta("person", None));
            r.properties.insert("ssn".into(), text("123-45-6789"));
            k.remember(r).unwrap();
        }
        deny(&k, "bob", "person", "properties", &["ssn"]);
        let mut r = RememberRequest::create(bob(), meta("person", None));
        r.properties.insert("ssn".into(), text("123-45-6789"));
        format!("{:?}", k.remember(r))
    };
    let (a, b) = (answer(true), answer(false));
    assert_eq!(a, b);
    assert!(a.contains("PropertyDenied"), "{a}");
}

#[test]
fn a_query_with_no_tenant_is_held_to_every_tenants_rules() {
    use aikoql_kernel::ir::{IrOp, Predicate};
    let k = mk();
    policy(
        &k,
        Some("acme"),
        &[
            ("effect", text("deny")),
            ("principal", text("bob")),
            ("action", text("read")),
            ("resource_type", text("person")),
            ("properties", names(&["ssn"])),
        ],
    );
    let plan = |tenant: Option<&str>| {
        vec![
            IrOp::Scan {
                type_name: "person".into(),
                subject: "bob".into(),
                roles: vec![],
                tenant: tenant.map(String::from),
            },
            IrOp::Filter {
                predicates: vec![Predicate::eq("ssn", text("1"))],
            },
        ]
    };
    // unscoped, the scan can reach acme's objects
    assert!(matches!(
        k.refuse_hidden_plan(&plan(None)),
        Err(KError::PropertyDenied { .. })
    ));
    assert!(k.refuse_hidden_plan(&plan(Some("acme"))).is_err());
    assert!(k.refuse_hidden_plan(&plan(Some("globex"))).is_ok());
}

// ---------------------------------------------------------------------------
// Search and the graph
// ---------------------------------------------------------------------------

#[test]
fn text_hit_only_in_hidden_property_is_not_returned() {
    let k = mk();
    let a = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text("zebra"))]);
    let b = readable_by_bob(&k, &[("name", text("zebra")), ("ssn", text("1"))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let q = |s: Subject| SimilarityQuery::new(s, 10, Fusion::TextOnly).with_text("zebra");
    let ids = |hits: Vec<ScoredKO>| hits.into_iter().map(|h| h.ko.koid).collect::<Vec<_>>();
    // admin finds both; bob finds only what he can see matching
    let all = ids(k.find_similar(q(admin())).unwrap());
    assert!(all.contains(&a) && all.contains(&b), "{all:?}");
    let got = ids(k.find_similar(q(bob())).unwrap());
    assert_eq!(got, vec![b]);
    // the score is the same as if the hidden value were anything else
    let k2 = mk();
    readable_by_bob(&k2, &[("name", text("Alice")), ("ssn", text("other"))]);
    let b2 = readable_by_bob(&k2, &[("name", text("zebra")), ("ssn", text("1"))]);
    deny(&k2, "bob", "person", "properties", &["ssn"]);
    let s1: Vec<f32> = k
        .find_similar(q(bob()))
        .unwrap()
        .iter()
        .map(|h| h.score)
        .collect();
    let s2: Vec<f32> = k2
        .find_similar(q(bob()))
        .unwrap()
        .iter()
        .map(|h| h.score)
        .collect();
    assert_eq!(s1, s2);
    let _ = b2;
}

#[test]
fn a_similarity_filter_on_a_hidden_property_is_refused() {
    let k = mk();
    readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let mut q = SimilarityQuery::new(bob(), 10, Fusion::TextOnly).with_text("Alice");
    q.filter = Some(PropertyFilter {
        type_name: Some("person".into()),
        required: vec![("ssn".into(), text(CANARY))],
    });
    assert!(matches!(
        k.find_similar(q),
        Err(KError::PropertyDenied { .. })
    ));
}

/// A person with an `employer` edge to a company, both readable by bob.
fn employed(k: &Kernel) -> (KOID, KOID) {
    let mut c = RememberRequest::create(admin(), meta("company", None));
    c.properties.insert("name".into(), text("Acme"));
    c.security = Some(SecurityDescriptor {
        owner: "root".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Read,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    let company = k.remember(c).unwrap().koid;
    let mut p = RememberRequest::create(admin(), meta("person", None));
    p.properties.insert("name".into(), text("Alice"));
    p.relationships = vec![
        RelationshipRef {
            rel_type: "employer".into(),
            target: company,
            direction: Direction::Outbound,
        },
        RelationshipRef {
            rel_type: "knows".into(),
            target: company,
            direction: Direction::Outbound,
        },
    ];
    p.security = Some(SecurityDescriptor {
        owner: "root".into(),
        acl: [Action::Read, Action::Write]
            .into_iter()
            .map(|action| AclEntry {
                principal: "bob".into(),
                action,
                effect: Effect::Allow,
            })
            .collect(),
        classification: None,
    });
    (k.remember(p).unwrap().koid, company)
}

#[test]
fn hidden_reference_property_hides_edge_both_ways() {
    let k = mk();
    let (person, company) = employed(&k);
    deny(&k, "bob", "person", "properties", &["employer"]);
    let rels = |ko: KnowledgeObject| {
        ko.relationships
            .into_iter()
            .map(|r| r.rel_type)
            .collect::<Vec<_>>()
    };
    assert_eq!(rels(k.get(bob(), &person).unwrap()), vec!["knows"]);
    let out = k
        .readable_edges(&bob(), &person, None, Direction::Outbound)
        .unwrap();
    assert_eq!(out, vec![("knows".to_string(), company)]);
    let inb = k
        .readable_edges(&bob(), &company, None, Direction::Inbound)
        .unwrap();
    assert_eq!(inb, vec![("knows".to_string(), person)]);
    // admin sees both edges
    let out = k
        .readable_edges(&admin(), &person, None, Direction::Outbound)
        .unwrap();
    assert_eq!(out.len(), 2);
    // an edge to an object bob cannot read is not listed either
    let mut hidden_co = RememberRequest::create(admin(), meta("company", None));
    hidden_co.properties.insert("name".into(), text("Secret"));
    let secret = k.remember(hidden_co).unwrap().koid;
    let mut up = RememberRequest::update(admin(), person, meta("person", None));
    up.properties = k.get(admin(), &person).unwrap().properties;
    up.relationships = k.get(admin(), &person).unwrap().relationships;
    up.relationships.push(RelationshipRef {
        rel_type: "knows".into(),
        target: secret,
        direction: Direction::Outbound,
    });
    k.remember(up).unwrap();
    let out = k
        .readable_edges(&bob(), &person, None, Direction::Outbound)
        .unwrap();
    assert!(!out.iter().any(|(_, t)| *t == secret), "{out:?}");
}

#[test]
fn a_masked_write_keeps_hidden_edges_and_cannot_add_them() {
    let k = mk();
    let (person, company) = employed(&k);
    deny(&k, "bob", "person", "properties", &["employer"]);
    let seen = k.get(bob(), &person).unwrap();
    let mut up = RememberRequest::update(bob(), person, seen.metadata.clone());
    up.properties = seen.properties.clone();
    up.relationships = seen.relationships.clone();
    k.remember(up).unwrap();
    let now = k.get(admin(), &person).unwrap();
    assert!(
        now.relationships.iter().any(|r| r.rel_type == "employer"),
        "kept"
    );
    // writing the hidden edge is writing the hidden property
    let mut up = RememberRequest::update(bob(), person, seen.metadata.clone());
    up.properties = seen.properties.clone();
    up.relationships = vec![RelationshipRef {
        rel_type: "employer".into(),
        target: company,
        direction: Direction::Outbound,
    }];
    assert!(matches!(k.remember(up), Err(KError::PropertyDenied { .. })));
}

#[test]
fn only_an_internal_service_is_outside_the_rules_not_a_name_or_a_role() {
    let k = mk();
    let id = person(
        &k,
        &admin(),
        None,
        &[("ssn", text("123")), ("name", text("a"))],
    );
    // a wildcard rule: every principal, every role
    deny(&k, "*", "person", "properties", &["ssn"]);
    let sees_ssn = |s: Subject| {
        k.get(KnowledgeContext::from(s), &id)
            .unwrap()
            .properties
            .contains_key("ssn")
    };
    // a caller that names itself "system" with the admin role is still a caller
    assert!(!sees_ssn(Subject::with_roles("system", &["admin"])));
    assert!(!sees_ssn(Subject::scoped(
        "system".into(),
        vec!["admin".into()],
        None
    )));
    // the process's own service reads and rewrites what the rule hides
    let svc = Subject::with_roles("sqlite-importer", &["admin"]).internal();
    assert!(sees_ssn(svc.clone()));
    assert!(k.property_mask(&svc, None, "person").unwrap().is_empty());
    let head = k.get(KnowledgeContext::from(svc.clone()), &id).unwrap();
    let mut req = RememberRequest::create(svc.clone(), meta("person", None));
    req.koid = Some(id);
    req.expected_version = Some(head.version);
    req.properties = head.properties.clone();
    req.properties.insert("ssn".into(), text("456"));
    k.remember(req).unwrap();
    let now = k.get(KnowledgeContext::from(svc), &id).unwrap();
    assert_eq!(now.properties.get("ssn"), Some(&text("456")));
}

#[test]
fn policy_change_invalidates_cached_results() {
    let k = mk();
    readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    let target: PropertyMap = [("name".to_string(), text("Alice"))].into_iter().collect();
    let p = k.predict(&bob(), "person", &target, 3).unwrap();
    let i = k.infer(&bob(), "person", "Alice").unwrap();
    wait_done(&k, p.job_id);
    wait_done(&k, i.job_id);
    assert!(format!("{:?}", k.predict_job_result(p.job_id).unwrap()).contains(CANARY));
    assert!(format!("{:?}", k.infer_job_result(i.job_id).unwrap()).contains(CANARY));

    deny(&k, "bob", "person", "properties", &["ssn"]);
    // a finished job answers under the policy in force now, not the one it ran under
    let merged = k.predict_job_result(p.job_id).unwrap();
    assert!(!format!("{merged:?}").contains(CANARY), "{merged:?}");
    let rows = k.infer_job_result(i.job_id).unwrap();
    assert_masked("infer", &rows.into_iter().map(|s| s.ko).collect::<Vec<_>>());
    // the same request again is a new job, computed under the new policy
    let p2 = k.predict(&bob(), "person", &target, 3).unwrap();
    let i2 = k.infer(&bob(), "person", "Alice").unwrap();
    assert_ne!(p2.job_id, p.job_id);
    assert_ne!(i2.job_id, i.job_id);
    wait_done(&k, p2.job_id);
    let merged = k.predict_job_result(p2.job_id).unwrap();
    assert!(!format!("{merged:?}").contains(CANARY), "{merged:?}");
}

// ---------------------------------------------------------------------------
// What bob sees never depends on what is hidden from him
// ---------------------------------------------------------------------------

/// Two people bob may read, one knowing the other; `hidden` is their ssn,
/// and the summary and vector are built from it, as an enricher would.
fn store_with_hidden(hidden: &str, vector: Vec<f32>) -> (Kernel, KOID, KOID) {
    let k = mk();
    let mut ids = Vec::new();
    for name in ["Alice", "Bob"] {
        let mut req = RememberRequest::create(admin(), meta("person", None));
        req.properties.insert("name".into(), text(name));
        req.properties.insert("ssn".into(), text(hidden));
        req.semantic = Some(SemanticBlock {
            embedding_model: Some("test".into()),
            embedding: Some(vector.clone()),
            confidence: None,
            source: None,
            summary: Some(format!("{name} {hidden}")),
        });
        req.relationships = ids
            .iter()
            .map(|t| RelationshipRef {
                rel_type: "knows".into(),
                target: *t,
                direction: Direction::Outbound,
            })
            .collect();
        req.security = Some(SecurityDescriptor {
            owner: "root".into(),
            acl: vec![AclEntry {
                principal: "bob".into(),
                action: Action::Read,
                effect: Effect::Allow,
            }],
            classification: None,
        });
        ids.push(k.remember(req).unwrap().koid);
    }
    deny(&k, "bob", "person", "properties", &["ssn"]);
    (k, ids[0], ids[1])
}

/// Everything bob can ask, as text: two stores must give the same.
fn what_bob_sees(k: &Kernel, a: KOID, b: KOID, probe: &str) -> String {
    let mut out = Vec::new();
    out.push(format!("{:?}", k.get(bob(), &a)));
    out.push(format!("{:?}", k.get_many(bob(), &[a, b])));
    out.push(format!("{:?}", k.history(bob(), &b)));
    out.push(format!("{:?}", k.scan_by_type(&bob(), "person")));
    out.push(format!("{:?}", k.trace(bob(), &b)));
    out.push(format!("{:?}", k.prove(bob(), &b)));
    out.push(format!("{:?}", k.explain(bob(), &b, None)));
    out.push(format!(
        "{:?}",
        k.readable_edges(&bob(), &b, None, Direction::Outbound)
    ));
    for q in [
        SimilarityQuery::new(bob(), 5, Fusion::TextOnly).with_text("Alice"),
        // the hidden value of one store, asked of both
        SimilarityQuery::new(bob(), 5, Fusion::TextOnly).with_text(probe),
        SimilarityQuery::new(bob(), 5, Fusion::VectorOnly).with_vector(vec![1.0, 0.0, 0.0]),
        SimilarityQuery::new(bob(), 5, Fusion::Rrf { k0: 60 }).with_vector(vec![1.0, 0.0, 0.0]),
    ] {
        out.push(format!("{:?}", k.find_similar(q)));
    }
    out.push(format!(
        "{:?}",
        k.eval_contradictions(EvalContradictionQuery {
            context: bob().into(),
            type_name: "person".into(),
            property: "name".into(),
            similarity_threshold: 0.0,
            max_results: 10,
        })
    ));
    out.join("\n")
}

#[test]
fn masked_results_do_not_depend_on_hidden_values() {
    let probe = "123-45-6789";
    let (k1, a1, b1) = store_with_hidden(probe, vec![1.0, 0.0, 0.0]);
    let (k2, a2, b2) = store_with_hidden(
        "a much longer hidden value 000-00-0000",
        vec![0.0, 1.0, 0.0],
    );
    assert_eq!((a1, b1), (a2, b2), "the same history mints the same ids");
    let (s1, s2) = (
        what_bob_sees(&k1, a1, b1, probe),
        what_bob_sees(&k2, a2, b2, probe),
    );
    assert!(s1.contains("Alice") && s1.contains("knows"), "{s1}");
    assert!(!s1.contains(probe), "{s1}");
    for (i, (x, y)) in s1.lines().zip(s2.lines()).enumerate() {
        assert_eq!(x, y, "line {i} differs");
    }
    assert_eq!(s1, s2);
}

// ---------------------------------------------------------------------------
// Seeded policy fuzz against an independent oracle
// ---------------------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[(self.next() % xs.len() as u64) as usize]
    }
    fn subset(&mut self, xs: &[&'static str]) -> Vec<&'static str> {
        let s: Vec<_> = xs
            .iter()
            .copied()
            .filter(|_| self.next().is_multiple_of(2))
            .collect();
        if s.is_empty() {
            vec![xs[0]]
        } else {
            s
        }
    }
}

const PROPS: [&str; 4] = ["p0", "p1", "p2", "p3"];

/// The rule as the oracle reads it: `None` names are a malformed rule.
struct Spec {
    tenant: Option<&'static str>,
    principal: Option<&'static str>,
    ty: Option<&'static str>,
    except: bool,
    names: Option<Vec<&'static str>>,
}

fn oracle_visible(rules: &[Spec], tenant: Option<&str>, ty: &str) -> BTreeSet<String> {
    let mine = ["bob", "r1", "r2"];
    let (mut hidden, mut only): (BTreeSet<&str>, Option<BTreeSet<&str>>) = (BTreeSet::new(), None);
    for r in rules {
        let applies = r.tenant.is_none_or(|t| Some(t) == tenant)
            && r.principal.is_none_or(|p| mine.contains(&p))
            && r.ty.is_none_or(|t| t == ty);
        if !applies {
            continue;
        }
        match (&r.names, r.except) {
            (Some(n), false) => hidden.extend(n.iter().copied()),
            (Some(n), true) => {
                let n: BTreeSet<&str> = n.iter().copied().collect();
                only = Some(match only {
                    None => n,
                    Some(o) => o.intersection(&n).copied().collect(),
                })
            }
            (None, _) => only = Some(BTreeSet::new()),
        }
    }
    PROPS
        .iter()
        .filter(|p| !hidden.contains(*p) && only.as_ref().is_none_or(|o| o.contains(*p)))
        .map(|p| p.to_string())
        .collect()
}

#[test]
fn seeded_policy_fuzz_matches_the_oracle() {
    let mut rng = Rng(0x5EED_F00D);
    for round in 0..150 {
        let k = mk();
        role(&k, "r1", &["r2"]);
        let mut objects = Vec::new();
        for ty in ["t0", "t1"] {
            for tenant in [None, Some("acme")] {
                let mut req = RememberRequest::create(admin(), meta(ty, tenant));
                for p in PROPS {
                    req.properties.insert(p.into(), text(&format!("{p}-value")));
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
                objects.push((k.remember(req).unwrap().koid, ty, tenant));
            }
        }
        let mut specs = Vec::new();
        for _ in 0..1 + rng.next() % 4 {
            let tenant = *rng.pick(&[None, Some("acme"), Some("globex")]);
            let principal = *rng.pick(&["bob", "r1", "r2", "eve", "*"]);
            let ty = *rng.pick(&["t0", "t1", "*"]);
            let except = rng.next().is_multiple_of(2);
            let key = if except {
                "except_properties"
            } else {
                "properties"
            };
            let names = rng.subset(&PROPS);
            let mut fields = vec![
                ("principal", text(principal)),
                ("resource_type", text(ty)),
                ("effect", text("deny")),
                ("action", text(rng.pick(&["read", "*"]))),
                (key, names_value(&names)),
            ];
            // one rule in four is malformed in one of the ways a deploy can be
            let malformed = match rng.next() % 12 {
                0 => {
                    fields[2] = ("effect", text("allow"));
                    true
                }
                1 => {
                    fields[3] = ("action", text("write"));
                    true
                }
                2 => {
                    fields[4] = (key, text("p0"));
                    true
                }
                _ => false,
            };
            policy(&k, tenant, &fields);
            let w = |s: &'static str| (s != "*").then_some(s);
            specs.push(Spec {
                tenant,
                principal: w(principal),
                ty: w(ty),
                except,
                names: (!malformed).then_some(names),
            });
        }
        // a non-admin reads a tenant's rows only when scoped to it
        let reader_in = |t: Option<&str>| {
            let r = Subject::with_roles("bob", &["r1"]);
            match t {
                Some(t) => r.in_tenant(t),
                None => r,
            }
        };
        for (id, ty, tenant) in &objects {
            let reader = reader_in(*tenant);
            let want = oracle_visible(&specs, *tenant, ty);
            let got: BTreeSet<String> = k
                .get(reader.clone(), id)
                .unwrap()
                .properties
                .keys()
                .cloned()
                .collect();
            assert_eq!(got, want, "round {round}: {ty} in {tenant:?}");
            let mask = k.property_mask(&reader, *tenant, ty).unwrap();
            let by_mask: BTreeSet<String> = PROPS
                .iter()
                .filter(|p| !mask.hides(p))
                .map(|p| p.to_string())
                .collect();
            assert_eq!(by_mask, want, "round {round}: mask of {ty} in {tenant:?}");
        }
        // a scan answers as the gets do
        for (ty, tenant) in [
            ("t0", None),
            ("t1", None),
            ("t0", Some("acme")),
            ("t1", Some("acme")),
        ] {
            let seen = k.scan_by_type(&reader_in(tenant), ty).unwrap();
            assert_eq!(seen.len(), 1, "round {round}: scan of {ty} in {tenant:?}");
            for ko in seen {
                let want = oracle_visible(&specs, ko.metadata.tenant.as_deref(), ty);
                let got: BTreeSet<String> = ko.properties.keys().cloned().collect();
                assert_eq!(got, want, "round {round}: scan of {ty}");
            }
        }
    }
}

fn names_value(xs: &[&str]) -> Value {
    names(xs)
}

// ---------------------------------------------------------------------------
// Hostile property names match exactly, never loosely
// ---------------------------------------------------------------------------

#[test]
fn hostile_property_names_are_matched_exactly() {
    let long = "s".repeat(10_000);
    let hostile: Vec<String> = [
        "ssn",
        "\u{0455}sn", // Cyrillic dze, looks like "ssn"
        "SSN",
        "ssn ",
        " ssn",
        "s\u{0}sn",
        "ss\u{200b}n", // zero-width space
        "*",
        "ssn*",
        "%",
        "a\"b",
        "ssn.inner",
        "🔒",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([long.clone()])
    .collect();
    let k = mk();
    let props: Vec<(&str, Value)> = hostile.iter().map(|n| (n.as_str(), text("v"))).collect();
    let id = readable_by_bob(&k, &props);
    // bob may write it too, so a refusal can only be the rule's
    let head = k.get(admin(), &id).unwrap();
    let mut grant = RememberRequest::create(admin(), meta("person", None));
    grant.koid = Some(id);
    grant.expected_version = Some(head.version);
    grant.properties = head.properties.clone();
    grant.security = Some(SecurityDescriptor {
        owner: "root".into(),
        acl: [Action::Read, Action::Write]
            .into_iter()
            .map(|action| AclEntry {
                principal: "bob".into(),
                action,
                effect: Effect::Allow,
            })
            .collect(),
        classification: None,
    });
    k.remember(grant).unwrap();
    // the rule names "ssn", the literal "*", the zero-width one and the long one
    let hide = ["ssn", "*", "ss\u{200b}n", long.as_str()];
    deny(&k, "bob", "person", "properties", &hide);
    let seen = k.get(bob(), &id).unwrap();
    for n in &hostile {
        assert_eq!(
            seen.properties.contains_key(n),
            !hide.contains(&n.as_str()),
            "{:?}",
            n.chars().take(20).collect::<String>()
        );
    }
    // bob may still write what he sees, and never a hidden name
    let writes = |name: &str| {
        let head = k.get(admin(), &id).unwrap();
        let mut req = RememberRequest::create(bob(), meta("person", None));
        req.koid = Some(id);
        req.expected_version = Some(head.version);
        req.properties.insert(name.into(), text("w"));
        k.remember(req)
    };
    for n in &hostile {
        let r = writes(n);
        if hide.contains(&n.as_str()) {
            assert!(
                matches!(r, Err(KError::PropertyDenied { .. })),
                "{:?}: {r:?}",
                n.chars().take(20).collect::<String>()
            );
        } else {
            assert!(
                r.is_ok(),
                "{:?}: {r:?}",
                n.chars().take(20).collect::<String>()
            );
        }
    }
}

#[test]
fn masked_answers_are_counted_never_named() {
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    k.get(bob(), &id).unwrap();
    assert_eq!(k.masked_objects_served(), 0, "nothing hidden yet");
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let before = aikoql_kernel::masked_on_this_thread();
    k.get(bob(), &id).unwrap();
    k.scan_by_type(&bob(), "person").unwrap();
    assert_eq!(
        k.masked_objects_served(),
        2,
        "a policy change keeps the count"
    );
    assert_eq!(aikoql_kernel::masked_on_this_thread() - before, 2);
    // an unmasked reader adds nothing
    k.get(admin(), &id).unwrap();
    assert_eq!(k.masked_objects_served(), 2);
}

/// R68-02: a policy redeployed in place (the same object, updated) is in
/// force as its latest version only: the old property list stops hiding,
/// the new one starts, and an update to a malformed list fails closed.
#[test]
fn a_redeployed_policy_is_in_force_as_its_latest_version_only() {
    let k = mk();
    let fields = |props: Value| {
        vec![
            ("name", text("p")),
            ("effect", text("deny")),
            ("principal", text("bob")),
            ("action", text("read")),
            ("resource_type", text("person")),
            ("properties", props),
        ]
    };
    let mut req = RememberRequest::create(admin(), meta("aikoql:policy", None));
    for (key, v) in fields(names(&["ssn"])) {
        req.properties.insert(key.into(), v);
    }
    let p = k.remember(req).unwrap().koid;
    let bob = Subject::new("bob");
    let mask = |k: &Kernel| k.property_mask(&bob, None, "person").unwrap();
    assert!(mask(&k).hides("ssn") && !mask(&k).hides("dob"));

    let redeploy = |props: Value| {
        let mut up = RememberRequest::update(admin(), p, meta("aikoql:policy", None));
        for (key, v) in fields(props) {
            up.properties.insert(key.into(), v);
        }
        k.remember(up).unwrap();
    };
    redeploy(names(&["dob"]));
    assert!(
        mask(&k).hides("dob") && !mask(&k).hides("ssn"),
        "the old list must stop hiding once the policy is redeployed"
    );
    redeploy(Value::List(vec![]));
    assert!(
        mask(&k).hides("name") && mask(&k).hides("ssn"),
        "an update to a malformed list hides every property of the type"
    );
}

#[test]
fn a_bound_reader_sees_extension_ids_and_links_but_no_free_text() {
    let k = mk();
    let id = readable_by_bob(&k, &[("name", text("Alice"))]);
    // a caller's own extension is opaque text; the kernel's keep their shape
    let mut up = RememberRequest::create(admin(), meta("person", None));
    up.koid = Some(id);
    up.expected_version = Some(1);
    up.properties.insert("name".into(), text("Alice"));
    up.extensions
        .insert("comment".into(), text(&format!("comment {CANARY}")));
    up.extensions.insert(
        "resolution_rationale".into(),
        text(&format!("ruled {CANARY}")),
    );
    k.remember(up).unwrap();
    let mut inv = InvalidationRequest::new(admin(), id);
    inv.evidence = vec![Evidence::new("src/hr.rs", EvidenceMethod::AgentAnalysis)
        .with_location(format!("line of {CANARY}"))];
    inv.reason = Some(format!("because {CANARY}"));
    k.invalidate(inv).unwrap();
    // unbound: the text is there to hide
    assert!(format!("{:?}", k.get(admin(), &id).unwrap().extensions).contains(CANARY));
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let ext = k.get(bob(), &id).unwrap().extensions;
    assert!(!format!("{ext:?}").contains(CANARY), "{ext:?}");
    let shown = format!("{ext:?}");
    assert!(
        shown.contains("src/hr.rs"),
        "the evidence link stays: {ext:?}"
    );
    assert!(ext.contains_key("invalidation"), "{ext:?}");
    assert!(ext.contains_key("authority"), "{ext:?}");
    assert!(!ext.contains_key("comment"), "{ext:?}");
    assert!(!ext.contains_key("resolution_rationale"), "{ext:?}");
    // the kernel's records still read as records: an invalidated object never looks live
    let (seen, full) = (k.get(bob(), &id).unwrap(), k.get(admin(), &id).unwrap());
    assert!(seen.invalidation().is_some(), "{ext:?}");
    let hist = |ko: &KnowledgeObject| match ko.extensions.get("epistemic_history") {
        Some(Value::List(xs)) => xs.len(),
        _ => 0,
    };
    assert_eq!(hist(&seen), hist(&full));
    assert_eq!(seen.evidence().len(), full.evidence().len());
    assert!(!format!("{:?}", k.prove(bob(), &id).unwrap()).contains(CANARY));
}

#[test]
fn explain_and_trace_give_a_bound_reader_no_free_text() {
    let k = mk();
    let src = readable_by_bob(&k, &[("name", text("Alice"))]);
    let mut d = DeriveRequest::new(bob(), "person");
    d.properties.insert("name".into(), text("Alice"));
    d.sources = vec![src];
    d.operation = format!("op {CANARY}");
    d.model = Some(format!("model {CANARY}"));
    d.reason = Some(format!("why {CANARY}"));
    d.evidence = vec![Evidence::new("src/hr.rs", EvidenceMethod::AgentAnalysis)
        .with_location(format!("line of {CANARY}"))];
    let id = k.derive(d).unwrap().koid;
    let mut up = RememberRequest::create(bob(), meta("person", None));
    up.koid = Some(id);
    up.expected_version = Some(1);
    up.properties.insert("name".into(), text("Alice"));
    up.note = Some(format!("note {CANARY}"));
    k.remember(up).unwrap();
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let got = k.get(bob(), &id).unwrap();
    assert!(!format!("{:?}", got.extensions).contains(CANARY), "{got:?}");
    assert!(got.derivation().is_some_and(|d| d.sources == vec![src]));
    let ex = k.explain(bob(), &id, None).unwrap();
    assert!(!format!("{ex:?}").contains(CANARY), "explain: {ex:?}");
    assert_eq!(ex.source.as_deref(), Some("src/hr.rs"));
    let tr = k.trace(bob(), &id).unwrap();
    assert!(!format!("{tr:?}").contains(CANARY), "trace: {tr:?}");
}

#[test]
fn similarity_hits_and_scores_do_not_depend_on_a_hidden_value() {
    let run = |ssn: &str, who: Subject| {
        let k = mk();
        readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(ssn))]);
        readable_by_bob(&k, &[("name", text("Carol")), ("ssn", text("otter99"))]);
        deny(&k, "bob", "person", "properties", &["ssn"]);
        let q = SimilarityQuery::new(who, 5, Fusion::TextOnly).with_text("zebra42 Alice");
        k.find_similar(q)
            .unwrap()
            .iter()
            .map(|s| format!("{:?} {:.4}", s.ko.properties.get("name"), s.score))
            .collect::<Vec<_>>()
    };
    // control: the hidden value does move an unbound reader's scores
    assert_ne!(run("zebra42", admin()), run("lynx77", admin()));
    assert_eq!(run("zebra42", bob()), run("lynx77", bob()));
}

#[test]
fn a_job_finished_before_the_rule_is_masked_when_read_after_it() {
    let k = mk();
    readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(CANARY))]);
    let early = k.infer(&bob(), "person", "Alice").unwrap();
    wait_done(&k, early.job_id);
    let target: PropertyMap = [("name".to_string(), text("Alice"))].into_iter().collect();
    let p_early = k.predict(&bob(), "person", &target, 3).unwrap();
    wait_done(&k, p_early.job_id);
    // control: before the rule bob sees the value
    assert!(format!("{:?}", k.infer_job_result(early.job_id).unwrap()).contains(CANARY));
    deny(&k, "bob", "person", "properties", &["ssn"]);
    let got = k.infer_job_result(early.job_id).unwrap();
    assert!(
        !format!("{got:?}").contains(CANARY),
        "stored result read after the rule"
    );
    let again = k.infer(&bob(), "person", "Alice").unwrap();
    wait_done(&k, again.job_id);
    let got = k.infer_job_result(again.job_id).unwrap();
    assert!(
        !format!("{got:?}").contains(CANARY),
        "re-asked after the rule"
    );
    let got = k.predict_job_result(p_early.job_id).unwrap();
    assert!(
        !format!("{got:?}").contains(CANARY),
        "predict read after the rule"
    );
    let p_again = k.predict(&bob(), "person", &target, 3).unwrap();
    wait_done(&k, p_again.job_id);
    let got = k.predict_job_result(p_again.job_id).unwrap();
    assert!(
        !format!("{got:?}").contains(CANARY),
        "predict re-asked after the rule"
    );
}

/// R68-05: a bound reader searches without the indexes, so its search is refused before it
/// starts when its scope holds more objects than the cap; it never returns a partial answer and
/// never falls back to an index. Whether it is refused depends only on how many objects there
/// are, never on what their hidden properties hold.
#[test]
fn a_masked_search_past_the_cap_is_refused_before_it_examines_anything() {
    let persons = PropertyFilter {
        type_name: Some("person".into()),
        required: vec![],
    };
    let q = |s: Subject| {
        SimilarityQuery::new(s, 5, Fusion::TextOnly)
            .with_text("Alice")
            .with_filter(persons.clone())
    };
    let mut outcomes = Vec::new();
    for hidden in ["first", "second"] {
        let k = mk().with_masked_scan_cap(3);
        deny(&k, "bob", "person", "properties", &["ssn"]);
        for i in 0..3 {
            readable_by_bob(
                &k,
                &[
                    ("name", text("Alice")),
                    ("ssn", text(&format!("{hidden}{i}"))),
                ],
            );
        }
        let at_cap = k.find_similar(q(bob())).unwrap();
        assert_eq!(at_cap.len(), 3, "at the cap the search is answered");
        readable_by_bob(&k, &[("name", text("Alice")), ("ssn", text(hidden))]);
        let before = k.masked_objects_served();
        let refused = k.find_similar(q(bob())).expect_err("past the cap");
        let msg = refused.to_string();
        assert!(matches!(refused, KError::InvalidQuery(_)), "{msg}");
        assert!(msg.contains("3"), "names the cap: {msg}");
        assert!(!msg.contains("ssn") && !msg.contains(hidden), "{msg}");
        assert_eq!(k.masked_objects_served(), before, "nothing was examined");
        // without a type filter the scope is every object: refused alike
        let unfiltered = SimilarityQuery::new(bob(), 5, Fusion::TextOnly).with_text("Alice");
        assert!(k.find_similar(unfiltered).is_err());
        // a reader no rule binds uses the indexes and is answered
        assert_eq!(k.find_similar(q(admin())).unwrap().len(), 4);
        outcomes.push((at_cap.len(), msg));
    }
    assert_eq!(
        outcomes[0], outcomes[1],
        "hidden values never change the outcome"
    );
}
