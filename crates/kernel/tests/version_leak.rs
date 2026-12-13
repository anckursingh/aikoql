//! AIKOQL-005 (PR #76, coordinator decision on the advisor's finding): a write that names a stale
//! `expected_version` never tells a caller who may not read the object its current version. The
//! answer is the same whether the object is at version 1 or 3; a caller who may read it still
//! gets `found`, which clients retry with.

use aikoql_kernel::{
    AclEntry, Action, Effect, ImportGrant, KError, KResult, Kernel, KnowledgeContext, ManualClock,
    MemoryEngine, Metadata, RememberRequest, SecurityDescriptor, SplitRequest, Subject,
    TransactionOp, Value, KOID,
};
use std::sync::Arc;

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xA0E5,
    )
    .unwrap()
}

fn meta(tenant: Option<&str>, tags: &[&str]) -> Metadata {
    Metadata {
        type_name: "crm:customers".into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: tags.iter().map(|t| t.to_string()).collect(),
    }
}

fn importer() -> Subject {
    Subject::with_roles("importer", &["admin"]).internal()
}

/// An imported object at `at`, written `versions` times, that `writers` may write but not read.
fn imported(k: &Kernel, at: KOID, tenant: Option<&str>, versions: u64, writers: &[&str]) {
    for v in 0..versions {
        let mut r =
            RememberRequest::create(importer(), meta(tenant, &["imported", "source:sqlite"]));
        r.koid = Some(at);
        r.expected_version = Some(v);
        r.properties.insert("n".into(), Value::Int(v as i64));
        r.security = Some(SecurityDescriptor {
            owner: "importer".into(),
            acl: writers
                .iter()
                .map(|p| AclEntry {
                    principal: (*p).into(),
                    action: Action::Write,
                    effect: Effect::Allow,
                })
                .collect(),
            classification: None,
        });
        k.remember_imported(r, &ImportGrant::for_importer())
            .unwrap();
    }
}

fn at(n: u8) -> KOID {
    KOID([0xA0, 0xE5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, n])
}

/// The answer with the koid taken out (each case uses its own id).
fn answer<T>(r: KResult<T>, koid: KOID) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("{e}").replace(&koid.to_string(), "<koid>"),
    }
}

fn stale_write(
    k: &Kernel,
    who: &Subject,
    koid: KOID,
    tenant: Option<&str>,
    expected: u64,
) -> String {
    let mut r = RememberRequest::update(who.clone(), koid, meta(tenant, &[]));
    r.expected_version = Some(expected);
    answer(k.remember(r), koid)
}

/// Import ids are computed from the source, so a foreign-tenant caller can name one. A create
/// there (expected version 0) answers the same at version 1 and at version 3, and names no version.
#[test]
fn a_create_at_a_computed_import_id_never_tells_a_foreign_tenant_its_version() {
    let k = kernel();
    imported(&k, at(1), Some("tenant-a"), 1, &[]);
    imported(&k, at(2), Some("tenant-a"), 3, &[]);
    imported(&k, at(3), None, 1, &["*"]);
    imported(&k, at(4), None, 3, &["*"]);
    let eve = Subject::new("eve").in_tenant("tenant-b");
    for (one, three, tenant) in [(at(1), at(2), Some("tenant-b")), (at(3), at(4), None)] {
        let create = |koid| {
            let mut r = RememberRequest::create(eve.clone(), meta(tenant, &[]));
            r.koid = Some(koid);
            r.expected_version = Some(0);
            answer(k.remember(r), koid)
        };
        let (a, b) = (create(one), create(three));
        assert_eq!(a, b, "the answer depends on the stored version");
        assert!(!a.contains("found"), "{a}");
        // a right guess answers the same as a wrong one when eve may not write either
        if tenant.is_some() {
            assert_eq!(
                stale_write(&k, &eve, one, tenant, 1),
                a,
                "a right guess stands out"
            );
        }
    }
}

/// A caller who may write but not read: a stale version answers the same at version 1 and 3 and
/// names neither, on `remember` and on `transact`. A reader still gets `found`.
#[test]
fn a_writer_who_may_not_read_never_learns_the_version_but_a_reader_does() {
    let k = kernel();
    imported(&k, at(10), None, 1, &["bob"]);
    imported(&k, at(11), None, 3, &["bob"]);
    let bob = Subject::new("bob");
    assert!(k.get(bob.clone(), &at(10)).is_err());
    let (a, b) = (
        stale_write(&k, &bob, at(10), None, 7),
        stale_write(&k, &bob, at(11), None, 7),
    );
    assert_eq!(a, b);
    assert!(
        !a.contains("found") && a.contains("VERSION_CONFLICT"),
        "{a}"
    );
    let txn = |koid| {
        let mut r = RememberRequest::update(bob.clone(), koid, meta(None, &[]));
        r.expected_version = Some(7);
        answer(k.transact(vec![TransactionOp::new(bob.clone(), r)]), koid)
    };
    let (a, b) = (txn(at(10)), txn(at(11)));
    assert_eq!(a, b);
    assert!(!a.contains("found"), "{a}");
    // the reader keeps `found`
    let mut r = RememberRequest::update(importer(), at(11), meta(None, &[]));
    r.expected_version = Some(7);
    match k.remember(r) {
        Err(KError::VersionConflict { found: 3, .. }) => {}
        other => panic!("a reader gets the current version: {other:?}"),
    }
}

/// Two writes to one id in a batch: a caller who may not read the object learns nothing about its
/// version from the refusal (foreign tenant, or a writer who may not read).
#[test]
fn a_duplicate_id_in_a_batch_never_tells_a_non_reader_the_version() {
    let k = kernel();
    imported(&k, at(20), Some("tenant-a"), 1, &[]);
    imported(&k, at(21), Some("tenant-a"), 3, &[]);
    imported(&k, at(22), None, 1, &["bob"]);
    imported(&k, at(23), None, 3, &["bob"]);
    let eve = Subject::new("eve").in_tenant("tenant-b");
    let bob = Subject::new("bob");
    for (who, one, three, tenant) in [
        (&eve, at(20), at(21), Some("tenant-b")),
        (&bob, at(22), at(23), None),
    ] {
        let twice = |koid| {
            let op = || {
                TransactionOp::new(
                    who.clone(),
                    RememberRequest::update(who.clone(), koid, meta(tenant, &[])),
                )
            };
            answer(k.transact(vec![op(), op()]), koid)
        };
        let (a, b) = (twice(one), twice(three));
        assert_eq!(
            a, b,
            "{}: the answer depends on the stored version",
            who.name
        );
    }
}

/// A split replay answers only the original request: a caller who may write the subject but never
/// made the call gets one conflict, no koid and no version; the original caller replays fine.
#[test]
fn a_split_replay_never_answers_a_call_the_caller_never_made() {
    let k = kernel();
    let alice = Subject::new("alice");
    let o = at(30);
    let mut r = RememberRequest::create(alice.clone(), meta(None, &[]));
    r.koid = Some(o);
    r.expected_version = Some(0);
    r.properties.insert("n".into(), Value::Int(1));
    r.properties.insert("m".into(), Value::Int(2));
    r.security = Some(SecurityDescriptor {
        owner: "alice".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Write,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.remember(r).unwrap();
    let split = |who: &Subject, key: &str| {
        let mut sp = SplitRequest::new(KnowledgeContext::new(who.clone()), o);
        sp.b_properties.insert("n".into(), Value::Int(1));
        sp.reason = "split n off".into();
        sp.idempotency_key = Some(key.into());
        k.split(sp)
    };
    let first = split(&alice, "k").unwrap();
    // bob may write the subject but not read it: the replay is a call he never made
    let bob = Subject::new("bob");
    assert!(
        k.get(bob.clone(), &o).is_err(),
        "bob cannot read the subject"
    );
    match split(&bob, "k") {
        Err(KError::IdempotencyConflict(_)) => {}
        Err(e) => panic!("a call the caller never made answers differently: {e}"),
        Ok(_) => panic!("a call the caller never made is answered"),
    }
    // the original caller replays the same request and gets the original outcome
    let again = split(&alice, "k").unwrap();
    assert_eq!(again.new_entity, first.new_entity);
}

/// One caller, one key, two different subjects of the same type: the second split must not
/// receive the first's side B, and the original replay answers the version it stored, not the
/// live head.
#[test]
fn a_split_replay_binds_the_subject_and_answers_the_stored_version() {
    let k = kernel();
    let alice = Subject::new("alice");
    let mk = |o: KOID| {
        let mut r = RememberRequest::create(alice.clone(), meta(None, &[]));
        r.koid = Some(o);
        r.expected_version = Some(0);
        r.properties.insert("n".into(), Value::Int(1));
        r.properties.insert("m".into(), Value::Int(2));
        k.remember(r).unwrap()
    };
    let o1 = mk(at(40)).koid;
    let o2 = mk(at(41)).koid;
    let split = |o: KOID, key: &str| {
        let mut sp = SplitRequest::new(KnowledgeContext::new(alice.clone()), o);
        sp.b_properties.insert("n".into(), Value::Int(1));
        sp.reason = "split n off".into();
        sp.idempotency_key = Some(key.into());
        k.split(sp)
    };
    let first = split(o1, "k").unwrap();
    // the same caller and key, a different subject: never the first split's answer
    match split(o2, "k") {
        Err(KError::IdempotencyConflict(_)) => {}
        Err(e) => panic!("the other subject's split answers differently: {e}"),
        Ok(_) => panic!("the other subject's split is answered"),
    }
    // version the first subject once more, so the live head differs from the split-time version
    let mut u = RememberRequest::update(alice.clone(), o1, meta(None, &[]));
    u.expected_version = Some(first.original.1);
    u.properties.insert("m".into(), Value::Int(3));
    k.remember(u).unwrap();
    let again = split(o1, "k").unwrap();
    assert_eq!(again.new_entity, first.new_entity);
    assert_eq!(
        again.original.1, first.original.1,
        "the replay answers the stored version, not the live head"
    );
}
