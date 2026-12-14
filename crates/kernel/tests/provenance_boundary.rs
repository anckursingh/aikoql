//! AIKOQL-005 (PR #76 review): provenance tags (`imported`, `source:<kind>`, `src:<name>`) are
//! enforced by the kernel itself, on every generic write path (`remember`, `remember_retained`,
//! `transact`, a staged transaction), not only by the MCP/REST handlers. Only a write through
//! `remember_imported` with an `ImportGrant` may set them, and the error never names a tag or a
//! source.

use aikoql_kernel::{
    ImportGrant, Kernel, KnowledgeObject, ManualClock, MemoryEngine, Metadata, RememberRequest,
    Subject, TransactionOp, KOID,
};
use std::sync::Arc;

const PROVENANCE: [&str; 3] = ["imported", "source:postgres", "src:crm"];

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xA005,
    )
    .unwrap()
}

fn meta(tags: &[&str]) -> Metadata {
    Metadata {
        type_name: "crm:customers".into(),
        tenant: None,
        schema_version: 1,
        tags: tags.iter().map(|t| t.to_string()).collect(),
    }
}

/// An admin who holds no grant: even the strongest ordinary caller is not the importer.
fn ops() -> Subject {
    Subject::with_roles("ops", &["admin"])
}

fn importer() -> Subject {
    Subject::with_roles("importer", &["admin"]).internal()
}

fn koid(n: u8) -> KOID {
    let mut b = [0u8; 16];
    b[0] = 0xA0;
    b[15] = n;
    KOID(b)
}

/// A create at a chosen koid, so a test can look for it after a refused batch.
fn create_at(who: Subject, k: KOID, tags: &[&str]) -> RememberRequest {
    let mut r = RememberRequest::create(who, meta(tags));
    r.koid = Some(k);
    r.expected_version = Some(0);
    r
}

fn imported_object(k: &Kernel) -> KOID {
    let at = koid(1);
    k.remember_imported(
        create_at(importer(), at, &PROVENANCE),
        &ImportGrant::for_importer(),
    )
    .unwrap();
    at
}

fn native_object(k: &Kernel) -> KOID {
    k.remember(RememberRequest::create(ops(), meta(&["mine"])))
        .unwrap()
        .koid
}

fn get(k: &Kernel, at: &KOID) -> KnowledgeObject {
    k.get(ops(), at).unwrap()
}

fn sorted(mut t: Vec<String>) -> Vec<String> {
    t.sort();
    t
}

/// A refusal is an error whose text names no tag value and no source.
fn refused<T: std::fmt::Debug>(r: aikoql_kernel::KResult<T>, case: &str) {
    let e = r.expect_err(case);
    let text = format!("{e} {e:?}");
    for leak in ["crm", "other", "postgres", "mongodb", "src:", "source:"] {
        assert!(
            !text.contains(leak),
            "{case}: the error names `{leak}`: {text}"
        );
    }
}

/// Owner case 1: a direct kernel create carrying provenance is refused for an ordinary caller,
/// all three tags together and each one alone, on `remember` and `remember_retained`.
#[test]
fn a_create_with_provenance_is_refused() {
    let k = kernel();
    refused(
        k.remember(RememberRequest::create(ops(), meta(&PROVENANCE))),
        "all three",
    );
    for t in PROVENANCE {
        refused(k.remember(RememberRequest::create(ops(), meta(&[t]))), t);
        refused(
            k.remember_retained(RememberRequest::create(ops(), meta(&[t])), 60_000),
            "retained",
        );
    }
    assert!(k.scan_by_type(&ops(), "crm:customers").unwrap().is_empty());
}

/// Owner case 2: a direct kernel update of a native object cannot add any provenance tag.
#[test]
fn an_update_of_a_native_object_cannot_add_provenance() {
    let k = kernel();
    let at = native_object(&k);
    for t in PROVENANCE {
        refused(
            k.remember(RememberRequest::update(ops(), at, meta(&["mine", t]))),
            t,
        );
    }
    let after = get(&k, &at);
    assert_eq!(after.version, 1);
    assert_eq!(after.metadata.tags, ["mine"]);
}

/// Owner case 3: a direct kernel update of an imported object cannot change its source identity
/// or add a second source tag; restating its own tags, or none, keeps them.
#[test]
fn an_update_of_an_imported_object_cannot_change_its_source() {
    let k = kernel();
    let at = imported_object(&k);
    for tags in [
        vec!["imported", "source:postgres", "src:other"],
        vec!["imported", "source:postgres", "src:crm", "src:other"],
        vec!["imported", "source:mongodb", "src:crm"],
        vec!["imported", "source:postgres", "source:mongodb", "src:crm"],
        vec!["src:other"],
    ] {
        refused(
            k.remember(RememberRequest::update(ops(), at, meta(&tags))),
            &tags.join(","),
        );
    }
    assert_eq!(get(&k, &at).version, 1);
    k.remember(RememberRequest::update(ops(), at, meta(&PROVENANCE)))
        .unwrap();
    k.remember(RememberRequest::update(ops(), at, meta(&["note"])))
        .unwrap();
    assert_eq!(
        sorted(get(&k, &at).metadata.tags),
        ["imported", "note", "source:postgres", "src:crm"]
    );
}

/// Owner case 4: the importer creates and re-imports and the object keeps exactly its tags; the
/// importer itself cannot move an object to another source.
#[test]
fn the_importer_creates_and_reimports_with_its_tags() {
    let k = kernel();
    let grant = ImportGrant::for_importer();
    let at = imported_object(&k);
    let mut again = RememberRequest::update(importer(), at, meta(&PROVENANCE));
    again
        .properties
        .insert("name".into(), aikoql_kernel::Value::Text("Ada".into()));
    k.remember_imported(again, &grant).unwrap();
    let ko = get(&k, &at);
    assert_eq!(ko.version, 2);
    assert_eq!(
        sorted(ko.metadata.tags),
        sorted(PROVENANCE.map(String::from).to_vec())
    );
    for tags in [
        vec!["imported", "source:postgres", "src:other"],
        vec!["imported", "source:mongodb", "src:crm"],
    ] {
        refused(
            k.remember_imported(RememberRequest::update(importer(), at, meta(&tags)), &grant),
            &tags.join(","),
        );
    }
    assert_eq!(get(&k, &at).version, 2);
}

/// Owner case 5: the same cases through a batch (`transact`) and a staged transaction; a refused
/// write commits nothing, not even the valid write staged before it.
#[test]
fn a_batch_or_transaction_with_a_forged_tag_commits_nothing() {
    let k = kernel();
    let imported = imported_object(&k);
    let native = native_object(&k);
    let fresh = koid(9);
    let bad_writes = [
        create_at(ops(), koid(10), &PROVENANCE),
        RememberRequest::update(ops(), native, meta(&["mine", "src:crm"])),
        RememberRequest::update(
            ops(),
            imported,
            meta(&["imported", "source:postgres", "src:other"]),
        ),
    ];
    for (i, bad) in bad_writes.into_iter().enumerate() {
        let good = create_at(ops(), fresh, &["fine"]);
        let touch = RememberRequest::update(ops(), native, meta(&["mine", "touched"]));
        refused(
            k.transact(vec![
                TransactionOp::new(ops(), good.clone()),
                TransactionOp::new(ops(), touch.clone()),
                TransactionOp::new(ops(), bad.clone()),
            ]),
            &format!("batch {i}"),
        );
        let mut t = k.begin_transaction(ops(), format!("a005-{i}")).unwrap();
        t.stage(good).unwrap();
        t.stage(touch).unwrap();
        // staging may refuse at once or at commit; either way nothing lands
        let staged = t.stage(bad);
        if staged.is_ok() {
            refused(t.commit(), &format!("txn {i}"));
        } else {
            refused(staged, &format!("txn stage {i}"));
        }
        assert!(
            k.get(ops(), &fresh).is_err(),
            "case {i}: the valid create committed"
        );
        assert!(
            k.get(ops(), &koid(10)).is_err(),
            "case {i}: the forged create committed"
        );
        assert_eq!(
            get(&k, &native).version,
            1,
            "case {i}: the valid update committed"
        );
        assert_eq!(get(&k, &native).metadata.tags, ["mine"]);
        assert_eq!(get(&k, &imported).version, 1);
    }
}

/// The check runs after authorization: a caller who may not write the object gets the same
/// answer with or without a provenance tag, so a refusal never reveals the object or its tags.
#[test]
fn a_caller_who_may_not_write_gets_the_same_answer_with_a_tag() {
    let k = kernel();
    let imported = imported_object(&k);
    let native = native_object(&k);
    let bob = Subject::new("bob");
    for at in [imported, native] {
        let plain = k
            .remember(RememberRequest::update(bob.clone(), at, meta(&[])))
            .expect_err("bob may not write");
        for t in ["src:other", "src:crm", "imported"] {
            let tagged = k
                .remember(RememberRequest::update(bob.clone(), at, meta(&[t])))
                .expect_err("bob may not write");
            assert_eq!(format!("{tagged:?}"), format!("{plain:?}"), "{t}");
            let batch = k
                .transact(vec![TransactionOp::new(
                    bob.clone(),
                    RememberRequest::update(bob.clone(), at, meta(&[t])),
                )])
                .expect_err("bob may not write");
            let batch_plain = k
                .transact(vec![TransactionOp::new(
                    bob.clone(),
                    RememberRequest::update(bob.clone(), at, meta(&[])),
                )])
                .expect_err("bob may not write");
            assert_eq!(
                format!("{batch:?}"),
                format!("{batch_plain:?}"),
                "batch {t}"
            );
        }
    }
}

/// Provenance tags are a set: duplicates collapse and the stored order is the same whatever
/// order the importer sent them in. Other tags keep the caller's order, before them.
#[test]
fn provenance_tags_are_a_set_in_a_fixed_order() {
    let k = kernel();
    let grant = ImportGrant::for_importer();
    k.remember_imported(
        create_at(
            importer(),
            koid(2),
            &[
                "src:crm",
                "x",
                "imported",
                "source:postgres",
                "imported",
                "src:crm",
            ],
        ),
        &grant,
    )
    .unwrap();
    k.remember_imported(
        create_at(
            importer(),
            koid(3),
            &["x", "source:postgres", "src:crm", "imported"],
        ),
        &grant,
    )
    .unwrap();
    let want = ["x", "imported", "source:postgres", "src:crm"];
    assert_eq!(get(&k, &koid(2)).metadata.tags, want);
    assert_eq!(get(&k, &koid(3)).metadata.tags, want);
    // an update that restates them in another order, twice over, stores the same set
    k.remember(RememberRequest::update(
        ops(),
        koid(2),
        meta(&["src:crm", "src:crm", "x", "imported"]),
    ))
    .unwrap();
    assert_eq!(get(&k, &koid(2)).metadata.tags, want);
}

/// The importer's tags have one shape: `imported`, exactly one `source:<kind>`, at most one
/// `src:<name>`, each value 1-64 characters of [A-Za-z0-9_-]. Anything else is refused, and an
/// ordinary update cannot slip a malformed value onto an imported object either.
#[test]
fn malformed_provenance_is_refused() {
    let k = kernel();
    let grant = ImportGrant::for_importer();
    let long = format!("src:{}", "a".repeat(65));
    let shapes: Vec<Vec<&str>> = vec![
        vec!["imported", "source:postgres", "src:"],
        vec!["imported", "source:postgres", "src:bad name"],
        vec!["imported", "source:postgres", "src:a\u{0}b"],
        vec!["imported", "source:postgres", "src:caf\u{e9}"],
        vec!["imported", "source:postgres", &long],
        vec!["imported", "source:", "src:crm"],
        vec!["imported", "source:post gres", "src:crm"],
        vec!["imported", "source:postgres", "src:crm", "src:other"],
        vec!["imported", "source:postgres", "source:mongodb", "src:crm"],
        vec!["source:postgres", "src:crm"],
        vec!["imported", "src:crm"],
    ];
    for (i, tags) in shapes.iter().enumerate() {
        refused(
            k.remember_imported(create_at(importer(), koid(40 + i as u8), tags), &grant),
            &format!("shape {i}"),
        );
    }
    let at = imported_object(&k);
    for t in ["src:", "src:bad name", "source:"] {
        refused(
            k.remember(RememberRequest::update(ops(), at, meta(&["imported", t]))),
            t,
        );
    }
    // a CLI import names no source: `imported` and one kind are enough
    k.remember_imported(
        create_at(importer(), koid(60), &["imported", "source:sqlite"]),
        &grant,
    )
    .unwrap();
}

/// PR #76 follow-up: the semantic operations that copy an existing object (split, supersede,
/// merge) go through the same check as any other write, and still work on imported objects. An
/// updated original restates its own stored tags, so it keeps its provenance. A newly made
/// object is a native one with no provenance: split's side B, supersede's successor, a merge of
/// two sources. A merge never carries both sources' `src:` tags. These operations commit through
/// `remember_locked`, the same path as `ingest_observation`, which passes the caller's own tags
/// straight through: that one is refused when they are provenance, so the path is checked.
#[test]
fn split_supersede_and_merge_of_imported_objects_keep_or_leave_provenance() {
    use aikoql_kernel::{MergeRequest, MergeStrategy, SplitRequest, SupersedeRequest, Value};
    let k = kernel();
    let grant = ImportGrant::for_importer();
    let import = |n: u8, tags: &[&str], props: &[(&str, &str)]| {
        let mut r = create_at(importer(), koid(n), tags);
        for (key, v) in props {
            r.properties.insert((*key).into(), Value::Text((*v).into()));
        }
        k.remember_imported(r, &grant).unwrap();
        koid(n)
    };
    let crm = import(70, &PROVENANCE, &[("name", "Ada"), ("city", "Pune")]);
    let other = import(
        71,
        &["imported", "source:mongodb", "src:other"],
        &[("name", "Ada L")],
    );
    let provenance = |at: &KOID| -> Vec<String> {
        get(&k, at)
            .metadata
            .tags
            .into_iter()
            .filter(|t| t == "imported" || t.starts_with("source:") || t.starts_with("src:"))
            .collect()
    };
    let crm_tags: Vec<String> = PROVENANCE.map(String::from).to_vec();

    let mut split = SplitRequest::new(ops(), crm);
    split
        .b_properties
        .insert("city".into(), Value::Text("Pune".into()));
    split.reason = "two people".into();
    let parts = k.split(split).expect("split of an imported object");
    assert_eq!(provenance(&crm), crm_tags, "side A keeps its provenance");
    assert!(
        provenance(&parts.new_entity.0).is_empty(),
        "side B is native"
    );

    let mut sup = SupersedeRequest::new(ops(), other, "crm:customers");
    sup.properties
        .insert("name".into(), Value::Text("Ada Lovelace".into()));
    sup.evidence = vec![aikoql_kernel::knowledge::evidence::Evidence::new(
        "doc/rename.md",
        aikoql_kernel::knowledge::evidence::EvidenceMethod::HumanProvided,
    )];
    let s = k.supersede(sup).expect("supersede of an imported object");
    assert_eq!(
        provenance(&other),
        ["imported", "source:mongodb", "src:other"],
        "the superseded object keeps its provenance"
    );
    assert!(
        provenance(&s.new.unwrap()).is_empty(),
        "the successor is native"
    );

    let a = import(72, &PROVENANCE, &[("name", "Grace")]);
    let b = import(
        73,
        &["imported", "source:mongodb", "src:other"],
        &[("name", "Grace H")],
    );
    let mut merge = MergeRequest::new(ops(), "crm:customers", vec![a, b]);
    merge.strategy = MergeStrategy::NewestWins;
    let merged = k.merge(merge).expect("merge of two imported objects");
    assert!(
        provenance(&merged.koid).is_empty(),
        "a merge carries neither source's tags"
    );
    assert_eq!(provenance(&a), crm_tags);

    // the shared commit path is checked: a semantic op that carries caller tags is refused
    let ingest = |tags: &[&str]| {
        let mut r = aikoql_kernel::IngestRequest::new(ops(), "crm:customers");
        r.tags = tags.iter().map(|t| t.to_string()).collect();
        r.properties
            .insert("name".into(), Value::Text("Linus".into()));
        r.evidence = vec![aikoql_kernel::knowledge::evidence::Evidence::new(
            "doc/ingest.md",
            aikoql_kernel::knowledge::evidence::EvidenceMethod::HumanProvided,
        )];
        k.ingest_observation(r)
    };
    refused(ingest(&PROVENANCE), "ingest_observation with provenance");
    refused(
        ingest(&["ingest-dir", "src:crm"]),
        "ingest_observation with src:",
    );
    ingest(&["ingest-dir", "auto"]).expect("ingest_observation with its own tags");
}

/// A caller who may write but not read an imported object: its provenance tags are dropped, as
/// the handlers drop them, so every guess answers the same and the stored tags stay. Internal
/// operations that restate the stored tags as that caller (split) keep working.
#[test]
fn a_write_only_caller_gets_one_answer_and_its_split_keeps_provenance() {
    use aikoql_kernel::{AclEntry, Action, Effect, SecurityDescriptor, SplitRequest, Value};
    let k = kernel();
    let at = koid(80);
    let mut r = create_at(importer(), at, &PROVENANCE);
    r.properties
        .insert("city".into(), Value::Text("Pune".into()));
    r.security = Some(SecurityDescriptor {
        owner: "importer".into(),
        acl: vec![AclEntry {
            principal: "bob".into(),
            action: Action::Write,
            effect: Effect::Allow,
        }],
        classification: None,
    });
    k.remember_imported(r, &ImportGrant::for_importer())
        .unwrap();
    let bob = Subject::new("bob");
    assert!(k.get(bob.clone(), &at).is_err(), "bob may not read");
    let mut split = SplitRequest::new(bob.clone(), at);
    split
        .b_properties
        .insert("city".into(), Value::Text("Pune".into()));
    split.reason = "two people".into();
    k.split(split)
        .expect("a write-only caller splits an imported object");
    assert_eq!(
        get(&k, &at).metadata.tags,
        PROVENANCE.map(String::from).to_vec()
    );
    for guess in [
        &["src:crm"][..],
        &["src:other"],
        &PROVENANCE,
        &["source:mongodb"],
    ] {
        k.remember(RememberRequest::update(bob.clone(), at, meta(guess)))
            .unwrap_or_else(|e| panic!("{guess:?}: {e}"));
        assert_eq!(
            get(&k, &at).metadata.tags,
            PROVENANCE.map(String::from).to_vec()
        );
    }
}

/// An idempotent retry is answered only for the same request, from a caller who may still write
/// the object; anything else is one conflict that names no object (red team F5/F6).
#[test]
fn a_replay_answers_only_the_same_request_from_a_caller_who_may_still_write() {
    use aikoql_kernel::{
        AclEntry, Action, Effect, KError, SecurityDescriptor, SplitRequest, Value,
    };
    let k = kernel();
    let acl = |who: &[&str]| SecurityDescriptor {
        owner: "alice".into(),
        acl: who
            .iter()
            .map(|p| AclEntry {
                principal: (*p).into(),
                action: Action::Write,
                effect: Effect::Allow,
            })
            .collect(),
        classification: None,
    };
    let mut c = create_at(Subject::new("alice"), koid(90), &["x"]);
    c.security = Some(acl(&["bob"]));
    c.properties
        .insert("city".into(), Value::Text("Pune".into()));
    k.remember(c).unwrap();
    let edit = || {
        let mut r = RememberRequest::update(Subject::new("bob"), koid(90), meta(&["x"]));
        r.properties
            .insert("city".into(), Value::Text("Pune".into()));
        r.idempotency_key = Some("bob-edit".into());
        r
    };
    let first = k.remember(edit()).unwrap();
    assert_eq!(
        k.remember(edit()).unwrap().version,
        first.version,
        "same request replays"
    );
    let conflict = |r: Result<(), KError>, case: &str| match r {
        Err(KError::IdempotencyConflict(m)) => assert!(!m.contains(&koid(90).to_string()), "{m}"),
        other => panic!("{case}: {other:?}"),
    };
    let mut other_tags = edit();
    other_tags.metadata.tags = vec!["y".into()]; // the same count, another tag
    conflict(k.remember(other_tags).map(|_| ()), "different tags");
    // alice withdraws bob's right to write: the same request no longer replays
    let mut revoke = RememberRequest::update(Subject::new("alice"), koid(90), meta(&["x"]));
    revoke
        .properties
        .insert("city".into(), Value::Text("Pune".into()));
    revoke.security = Some(acl(&[]));
    k.remember(revoke).unwrap();
    conflict(k.remember(edit()).map(|_| ()), "revoked writer");
    // split: a replay of the owner's key by a caller who may not write is refused
    let mut split = SplitRequest::new(Subject::new("alice"), koid(90));
    split
        .b_properties
        .insert("city".into(), Value::Text("Pune".into()));
    split.reason = "two".into();
    split.idempotency_key = Some("alice-split".into());
    k.split(split.clone()).unwrap();
    split.context = Subject::new("mallory").into();
    conflict(k.split(split).map(|_| ()), "split replay by a non-writer");
}
