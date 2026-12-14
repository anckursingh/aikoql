//! RED TEAM (PR #76 @ 52706e7e, AIKOQL-005): attacks on the kernel's provenance-tag boundary
//! through the kernel public API only. Each test states the claim it attacks and the
//! boundary-checklist class. A failing test here is a broken claim, not a broken test.

use aikoql_kernel::knowledge::governance::Publication;
use aikoql_kernel::knowledge::ontology::discover_ontology_with;
use aikoql_kernel::{
    AclEntry, Action, Effect, Evidence, EvidenceMethod, ImportGrant, IngestRequest, KResult,
    Kernel, KnowledgeObject, ManualClock, MemoryEngine, Metadata, OntologyDef, RememberRequest,
    SecurityDescriptor, Subject, TransactionOp, Value, KOID,
};
use std::sync::Arc;

mod ontology_shop;

const MARK: &str = "zq7secretsrc";

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0x7ED7,
    )
    .unwrap()
}

fn meta_t(ty: &str, tenant: Option<&str>, tags: &[&str]) -> Metadata {
    Metadata {
        type_name: ty.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: tags.iter().map(|t| t.to_string()).collect(),
    }
}

fn meta(tags: &[&str]) -> Metadata {
    meta_t("crm:customers", None, tags)
}

fn admin() -> Subject {
    Subject::with_roles("ops", &["admin"])
}

fn importer() -> Subject {
    Subject::with_roles("importer", &["admin"]).internal()
}

fn koid(n: u8) -> KOID {
    let mut b = [0u8; 16];
    b[0] = 0x7E;
    b[15] = n;
    KOID(b)
}

fn create_at(who: Subject, at: KOID, m: Metadata) -> RememberRequest {
    let mut r = RememberRequest::create(who, m);
    r.koid = Some(at);
    r.expected_version = Some(0);
    r
}

fn src_tag() -> String {
    format!("src:{MARK}")
}

fn grant() -> ImportGrant {
    ImportGrant::for_importer()
}

/// An imported object (owner `alice`) with an explicit security descriptor.
fn imported_with(k: &Kernel, at: KOID, tenant: Option<&str>, sec: SecurityDescriptor) -> KOID {
    let s = src_tag();
    let mut r = create_at(
        importer(),
        at,
        meta_t(
            "crm:customers",
            tenant,
            &["imported", "source:postgres", &s],
        ),
    );
    r.security = Some(sec);
    r.properties
        .insert("name".into(), Value::Text("Ada".into()));
    k.remember_imported(r, &grant()).unwrap();
    at
}

fn sorted(mut t: Vec<String>) -> Vec<String> {
    t.sort();
    t
}

fn no_leak<T: std::fmt::Debug>(r: &KResult<T>, case: &str) {
    if let Err(e) = r {
        let text = format!("{e} {e:?}");
        assert!(
            !text.contains(MARK) && !text.contains("wrongsrc"),
            "{case}: error names the sent value: {text}"
        );
    }
}

fn outcome<T>(r: &KResult<T>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => format!("{e}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Class 6 (cross-tenant / unreadable signals), class 2 (enforcement layer):
// a caller who may WRITE an object but not READ it. The docs say MCP/REST hide the tags of an
// object the caller cannot read ("a reply the same as for an object that does not exist").
// The kernel decides provenance after the write check against the stored version, so the kernel
// API (a public surface) answers differently for a right and a wrong `src:` guess.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt01_write_only_caller_cannot_probe_the_stored_source_name_via_remember() {
    let k = kernel();
    let at = imported_with(
        &k,
        koid(1),
        None,
        SecurityDescriptor {
            owner: "alice".into(),
            acl: vec![AclEntry {
                principal: "bob".into(),
                action: Action::Write,
                effect: Effect::Allow,
            }],
            classification: None,
        },
    );
    let bob = Subject::new("bob");
    // preconditions: bob may write, may not read
    assert!(k.get(bob.clone(), &at).is_err(), "bob must not read");
    k.remember(RememberRequest::update(bob.clone(), at, meta(&["x"])))
        .expect("bob may write");
    let s = src_tag();
    let right = k.remember(RememberRequest::update(bob.clone(), at, meta(&[&s])));
    let wrong = k.remember(RememberRequest::update(
        bob.clone(),
        at,
        meta(&["src:wrongsrc"]),
    ));
    no_leak(&right, "right");
    no_leak(&wrong, "wrong");
    assert_eq!(
        outcome(&right),
        outcome(&wrong),
        "a write-only caller learns the stored src: of an object it cannot read \
         (right guess vs wrong guess answer differently)"
    );
}

#[test]
fn rt02_write_only_caller_cannot_probe_the_stored_source_name_via_transact() {
    let k = kernel();
    let at = imported_with(
        &k,
        koid(2),
        None,
        SecurityDescriptor {
            owner: "alice".into(),
            acl: vec![AclEntry {
                principal: "bob".into(),
                action: Action::Write,
                effect: Effect::Allow,
            }],
            classification: None,
        },
    );
    let bob = Subject::new("bob");
    assert!(k.get(bob.clone(), &at).is_err(), "bob must not read");
    let s = src_tag();
    let probe = |t: &str| {
        k.transact(vec![TransactionOp::new(
            bob.clone(),
            RememberRequest::update(bob.clone(), at, meta(&[t])),
        )])
    };
    let right = probe(&s);
    let wrong = probe("src:wrongsrc");
    no_leak(&right, "right");
    no_leak(&wrong, "wrong");
    assert_eq!(
        outcome(&right),
        outcome(&wrong),
        "transact: right vs wrong src: guess answer differently for an unreadable object"
    );
}

/// A tenant-scoped subject may write (never read) an untenanted object an ACL lets it write
/// (auth.rs: "Writes are untouched"). The foreign-tenant caller must not tell `src:` guesses
/// apart.
#[test]
fn rt03_foreign_tenant_writer_cannot_probe_a_global_objects_source_name() {
    let k = kernel();
    let at = imported_with(
        &k,
        koid(3),
        None,
        SecurityDescriptor {
            owner: "alice".into(),
            acl: vec![AclEntry {
                principal: "*".into(),
                action: Action::Write,
                effect: Effect::Allow,
            }],
            classification: None,
        },
    );
    let eve = Subject::new("eve").in_tenant("tenant-b");
    assert!(k.get(eve.clone(), &at).is_err(), "eve must not read");
    let s = src_tag();
    let right = k.remember(RememberRequest::update(eve.clone(), at, meta(&[&s])));
    let wrong = k.remember(RememberRequest::update(
        eve.clone(),
        at,
        meta(&["src:wrongsrc"]),
    ));
    no_leak(&right, "right");
    no_leak(&wrong, "wrong");
    assert_eq!(
        outcome(&right),
        outcome(&wrong),
        "a tenant-b writer learns tenant-less object's src: by guessing"
    );
}

// ---------------------------------------------------------------------------------------------
// Class 2 (enforcement layer): every public write entry point that carries caller tags.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt04_ingest_observation_with_provenance_tags_is_refused_and_stores_nothing() {
    let k = kernel();
    for t in ["imported", "source:neo4j", &src_tag()] {
        let mut req = IngestRequest::new(admin(), "crm:customers");
        req.evidence = vec![Evidence::new("a.md", EvidenceMethod::DocExtraction)];
        req.tags = vec![t.to_string()];
        let r = k.ingest_observation(req);
        no_leak(&r, t);
        assert!(r.is_err(), "ingest_observation accepted {t}");
    }
    assert!(k
        .scan_by_type(&admin(), "crm:customers")
        .unwrap()
        .is_empty());
}

#[test]
fn rt05_publish_ontology_metadata_cannot_carry_provenance_tags() {
    let k = kernel();
    let def: OntologyDef = ontology_shop::shop();
    let publish = |tenant: &str, tags: &[&str]| {
        let who = admin().in_tenant(tenant);
        k.publish_ontology(Publication::direct(
            who,
            None,
            0,
            meta_t("x", Some(tenant), tags),
            def.to_property_map(),
        ))
    };
    // control: the same publication without provenance is accepted, so a refusal below is the tag
    let first = publish("t-ctl", &["ok"]);
    assert!(first.is_ok(), "control publish failed: {:?}", first.err());
    let s = src_tag();
    let r = publish("t-atk", &["imported", "source:neo4j", &s]);
    no_leak(&r, "publish");
    assert!(r.is_err(), "publish_ontology stored provenance tags");
}

#[test]
fn rt06_transact_records_cannot_set_provenance() {
    let k = kernel();
    let s = src_tag();
    let r = k.transact_records(vec![TransactionOp::new(
        admin(),
        create_at(admin(), koid(6), meta(&["imported", "source:postgres", &s])),
    )]);
    no_leak(&r, "records");
    assert!(r.is_err(), "transact_records stored provenance tags");
    assert!(k.get(admin(), &koid(6)).is_err());
}

#[test]
fn rt07_remember_retained_update_cannot_add_provenance() {
    let k = kernel();
    let at = k
        .remember(RememberRequest::create(admin(), meta(&["mine"])))
        .unwrap()
        .koid;
    let r = k.remember_retained(
        RememberRequest::update(admin(), at, meta(&["mine", "imported"])),
        60_000,
    );
    assert!(r.is_err(), "remember_retained added `imported`");
    assert_eq!(k.get(admin(), &at).unwrap().metadata.tags, ["mine"]);
}

// ---------------------------------------------------------------------------------------------
// Class 1 (forgery): ordinary writes with look-alike tags are ordinary tags; discovery must not
// trust them, and they must never be normalised into a real provenance tag.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt08_lookalike_tags_are_ordinary_and_discovery_treats_the_object_as_native() {
    let k = kernel();
    let variants = [
        "Imported",
        "IMPORTED",
        "imported ",
        " imported",
        "imported\0",
        "imported\u{200B}",
        "\u{0456}mported", // Cyrillic i
        "SOURCE:neo4j",
        "Source:neo4j",
        "source\u{FF1A}neo4j", // fullwidth colon
        "\u{0455}ource:neo4j", // Cyrillic s
        "source :neo4j",
        "SRC:crm",
        "src\u{FF1A}crm",
        "Src:crm",
    ];
    let at = k
        .remember({
            let mut r = RememberRequest::create(admin(), meta_t("Graphy", None, &variants));
            r.properties.insert("_draft".into(), Value::Int(1));
            r.properties
                .insert("labels".into(), Value::Text("L".into()));
            r.properties
                .insert("rel:KNOWS".into(), Value::Text("x".into()));
            r
        })
        .expect("look-alikes are ordinary tags")
        .koid;
    let ko = k.get(admin(), &at).unwrap();
    for t in &ko.metadata.tags {
        assert!(
            !aikoql_kernel::knowledge::system_columns::is_provenance_tag(t),
            "a look-alike was normalised into provenance: {t:?}"
        );
    }
    let (def, excluded) = discover_ontology_with(&[ko], &|_, _| false);
    assert!(
        excluded.is_empty(),
        "look-alike tags were trusted: {excluded:?}"
    );
    for p in ["_draft", "labels", "rel:KNOWS"] {
        assert!(def.property_defs.contains_key(p), "{p} lost");
    }
}

/// Tags smuggled through properties or extensions are not tags.
#[test]
fn rt09_provenance_in_properties_or_extensions_is_not_provenance() {
    let k = kernel();
    let mut r = RememberRequest::create(admin(), meta_t("Smuggle", None, &[]));
    r.properties.insert(
        "tags".into(),
        Value::List(vec![
            Value::Text("imported".into()),
            Value::Text("source:neo4j".into()),
        ]),
    );
    r.properties.insert("_x".into(), Value::Int(1));
    r.properties
        .insert("labels".into(), Value::Text("L".into()));
    let at = k.remember(r).unwrap().koid;
    let ko = k.get(admin(), &at).unwrap();
    assert!(ko.metadata.tags.is_empty());
    let (def, excluded) = discover_ontology_with(&[ko], &|_, _| false);
    assert!(excluded.is_empty(), "{excluded:?}");
    assert!(def.property_defs.contains_key("_x"));
    assert!(def.property_defs.contains_key("labels"));
}

// ---------------------------------------------------------------------------------------------
// Importer shape (class 1): the grant path accepts exactly one shape.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt10_importer_refuses_malformed_or_hostile_shapes() {
    let k = kernel();
    let long = format!("src:{}", "a".repeat(65));
    let bad: Vec<Vec<String>> = [
        vec!["source:postgres", "src:crm"],                 // no imported
        vec!["imported"],                                   // no kind
        vec!["imported", "source:"],                        // empty kind
        vec!["imported", "source:postgres", "src:"],        // empty name
        vec!["imported", "source:postgres", long.as_str()], // 65 chars
        vec!["imported", "source:postgres", "src:a b"],     // space
        vec!["imported", "source:postgres", "src:a:b"],     // colon
        vec!["imported", "source:postgres", "src:crm\0"],   // NUL
        vec!["imported", "source:postgres", "src:cr\u{043C}"], // Cyrillic m
        vec!["imported", "source:p\u{043E}stgres"],         // Cyrillic o
        vec!["imported", "source:postgres", "src:crm", "src:x"], // two names
        vec!["imported", "source:postgres", "source:sqlite"], // two kinds
        vec!["imported", "source:../etc"],                  // path
        vec!["imported", "source:postgres", "src:crm\n"],   // newline
    ]
    .iter()
    .map(|v| v.iter().map(|s| s.to_string()).collect())
    .collect();
    for (i, tags) in bad.iter().enumerate() {
        let refs: Vec<&str> = tags.iter().map(String::as_str).collect();
        let r = k.remember_imported(
            create_at(importer(), koid(100 + i as u8), meta(&refs)),
            &grant(),
        );
        assert!(r.is_err(), "importer accepted {tags:?}");
        assert!(k.get(admin(), &koid(100 + i as u8)).is_err());
    }
}

#[test]
fn rt11_reimport_can_never_change_kind_or_name_and_a_restated_subset_is_kept() {
    let k = kernel();
    let at = koid(11);
    k.remember_imported(
        create_at(
            importer(),
            at,
            meta(&["imported", "source:sqlite", "src:crm"]),
        ),
        &grant(),
    )
    .unwrap();
    for tags in [
        vec!["imported", "source:postgres", "src:crm"],
        vec!["imported", "source:sqlite", "src:other"],
        vec!["imported", "source:sqlite"], // drop the name
        vec!["imported", "source:SQLITE", "src:crm"],
        vec!["imported", "source:sqlite", "src:CRM"],
    ] {
        let mut r = RememberRequest::update(importer(), at, meta(&tags));
        r.properties.insert("n".into(), Value::Int(1));
        assert!(
            k.remember_imported(r, &grant()).is_err(),
            "re-import moved the object to {tags:?}"
        );
    }
    assert_eq!(
        sorted(k.get(admin(), &at).unwrap().metadata.tags),
        ["imported", "source:sqlite", "src:crm"]
    );
}

/// "An object never changes source": a native object, once written by its owner, should not be
/// adopted by the importer and become `imported` (discovery would then hide its `_` properties
/// and import treats it as the source's). The kernel's importer path checks only that a stored
/// kind/name is unchanged, and a native object has none.
#[test]
fn rt12_importer_cannot_adopt_an_existing_native_object() {
    let k = kernel();
    let at = koid(12);
    let mut native = create_at(admin(), at, meta_t("Note", None, &["mine"]));
    native.properties.insert("_private".into(), Value::Int(7));
    k.remember(native).unwrap();
    let mut r = RememberRequest::update(
        importer(),
        at,
        meta(&["imported", "source:sqlite", "src:crm"]),
    );
    r.properties.insert("_private".into(), Value::Int(7));
    let adopted = k.remember_imported(r, &grant());
    let tags = sorted(k.get(admin(), &at).unwrap().metadata.tags);
    assert!(
        adopted.is_err(),
        "a native object changed source to an import: stored tags now {tags:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Atomicity (class 7): a refused transaction commits nothing — not the journal, not the type
// index, not a recorded transaction id.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt13_refused_transaction_leaves_journal_index_and_txn_id_untouched() {
    let k = kernel();
    let native = k
        .remember(RememberRequest::create(admin(), meta(&["mine"])))
        .unwrap()
        .koid;
    let before_head = k.journal_head().unwrap();
    let before_types = k.type_koids("crm:customers").unwrap();
    let before_violations = k.violation_events().len();
    let good = create_at(admin(), koid(13), meta(&["fine"]));
    let bad = RememberRequest::update(admin(), native, meta(&["mine", "source:neo4j"]));
    let mut t = k.begin_transaction(admin(), "rt13").unwrap();
    t.stage(good.clone()).unwrap();
    let r = match t.stage(bad.clone()) {
        Ok(()) => t.commit().map(|_| ()),
        Err(e) => Err(e),
    };
    assert!(r.is_err());
    assert_eq!(k.journal_head().unwrap(), before_head, "journal moved");
    assert_eq!(k.type_koids("crm:customers").unwrap(), before_types);
    assert_eq!(k.violation_events().len(), before_violations);
    assert!(k.get(admin(), &koid(13)).is_err());
    // the id is not spent on a refused body: the same id with a clean body commits
    let mut t2 = k.begin_transaction(admin(), "rt13").unwrap();
    t2.stage(good).unwrap();
    let (res, deduped) = t2.commit().expect("clean retry under the same id");
    assert!(!deduped, "a refused txn's outcome was recorded");
    assert_eq!(res.len(), 1);
}

// ---------------------------------------------------------------------------------------------
// Idempotent replay (class 8, error classification): a create carrying provenance tags must be
// refused. The replay check runs before the provenance check, so a reused key answers Ok.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt14_a_create_with_provenance_and_a_reused_idempotency_key_is_refused() {
    let k = kernel();
    let mut first = RememberRequest::create(admin(), meta(&["mine"]));
    first.idempotency_key = Some("rt14-key".into());
    k.remember(first).unwrap();
    let s = src_tag();
    let mut forged = RememberRequest::create(admin(), meta(&["imported", "source:neo4j", &s]));
    forged.idempotency_key = Some("rt14-key".into());
    let r = k.remember(forged);
    assert!(
        r.is_err(),
        "a create carrying provenance tags answered Ok (idempotent replay ran first): {r:?}"
    );
}

/// The same through the importer's own key: a native caller who knows an importer write's
/// idempotency key gets Ok and that object's koid/version for a forged create.
#[test]
fn rt15_native_caller_replaying_an_importer_key_with_provenance_is_refused() {
    let k = kernel();
    let mut imp = create_at(importer(), koid(15), meta(&["imported", "source:sqlite"]));
    imp.idempotency_key = Some("sqlite-import-customers-x".into());
    k.remember_imported(imp, &grant()).unwrap();
    let nobody = Subject::new("mallory");
    let mut forged = RememberRequest::create(nobody, meta(&["imported", "source:sqlite"]));
    forged.idempotency_key = Some("sqlite-import-customers-x".into());
    let r = k.remember(forged);
    assert!(
        r.is_err(),
        "an ordinary caller's provenance-carrying create answered Ok via the importer's key: {r:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Concurrency (class 7): importer re-imports and native updates race; the stored provenance is
// never lost and never changes.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt16_concurrent_native_and_importer_writes_never_lose_or_move_provenance() {
    let k = Arc::new(kernel());
    let at = koid(16);
    k.remember_imported(
        create_at(
            importer(),
            at,
            meta(&["imported", "source:sqlite", "src:crm"]),
        ),
        &grant(),
    )
    .unwrap();
    let mut hs = Vec::new();
    for w in 0..4u8 {
        let k = Arc::clone(&k);
        hs.push(std::thread::spawn(move || {
            for i in 0..50i64 {
                let r = match w {
                    0 => {
                        let mut r = RememberRequest::update(
                            importer(),
                            at,
                            meta(&["imported", "source:sqlite", "src:crm"]),
                        );
                        r.properties.insert("n".into(), Value::Int(i));
                        k.remember_imported(r, &ImportGrant::for_importer())
                    }
                    1 => {
                        let mut r = RememberRequest::update(
                            importer(),
                            at,
                            meta(&["imported", "source:postgres", "src:evil"]),
                        );
                        r.properties.insert("n".into(), Value::Int(-i));
                        k.remember_imported(r, &ImportGrant::for_importer())
                    }
                    2 => k.remember(RememberRequest::update(admin(), at, meta(&[]))),
                    _ => {
                        let mut t = k.begin_transaction(admin(), format!("rt16-{i}")).unwrap();
                        let _ = t.stage(RememberRequest::update(admin(), at, meta(&["n"])));
                        t.commit().map(|_| aikoql_kernel::Remembered {
                            koid: at,
                            version: 0,
                            commit_ts: 0,
                            journal_seq: 0,
                        })
                    }
                };
                if w == 1 {
                    assert!(r.is_err(), "a racing re-import moved the source");
                }
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let ko = k.get(admin(), &at).unwrap();
    let prov: Vec<String> = sorted(ko.metadata.tags)
        .into_iter()
        .filter(|t| aikoql_kernel::knowledge::system_columns::is_provenance_tag(t))
        .collect();
    assert_eq!(prov, ["imported", "source:sqlite", "src:crm"]);
}

// ---------------------------------------------------------------------------------------------
// Class 1 (forgery): the grant is a public zero-sized type. The doc says only allow-listed
// modules mint it (enforced by scripts/check-governance-bypass.sh, a grep for `for_importer`).
// A grant obtained without naming `for_importer` is accepted by the kernel.
// ---------------------------------------------------------------------------------------------

#[test]
#[ignore = "disposition: any grant forged with unsafe code (transmute, mem::zeroed, \
            MaybeUninit) is outside Rust's safety boundary, and the in-process embedder is \
            trusted; check-governance-bypass.sh also refuses a production transmute \
            (rt_gate_transmuted_grant_is_caught)"]
fn rt17_a_grant_minted_without_for_importer_is_not_accepted() {
    let k = kernel();
    // SAFETY: ImportGrant is a ZST with a single private unit field; any bit pattern is valid.
    let forged: ImportGrant = unsafe { std::mem::transmute::<(), ImportGrant>(()) };
    let r = k.remember_imported(
        create_at(
            Subject::new("mallory"),
            koid(17),
            meta(&["imported", "source:neo4j"]),
        ),
        &forged,
    );
    assert!(
        r.is_err(),
        "a transmuted ImportGrant set provenance tags; the gate greps only for `for_importer`"
    );
}

// ---------------------------------------------------------------------------------------------
// Upgrade/restart (class 4) is only reachable through a persistent engine; MemoryEngine is the
// kernel tests' engine. A kernel clone shares storage: provenance survives a reopen-equivalent.
// ---------------------------------------------------------------------------------------------

#[test]
fn rt18_tombstoned_imported_object_cannot_be_recreated_with_forged_provenance() {
    let k = kernel();
    let at = koid(18);
    k.remember_imported(
        create_at(
            importer(),
            at,
            meta(&["imported", "source:sqlite", "src:crm"]),
        ),
        &grant(),
    )
    .unwrap();
    k.forget(
        admin(),
        &at,
        aikoql_kernel::ForgetMode::Tombstone,
        None,
        None,
    )
    .unwrap();
    // a native create at the same id, carrying the stored tags
    let r = k.remember(create_at(
        admin(),
        at,
        meta(&["imported", "source:sqlite", "src:crm"]),
    ));
    assert!(r.is_err(), "native create over a tombstone kept provenance");
    let r2 = k.remember(RememberRequest::update(
        admin(),
        at,
        meta(&["imported", "source:sqlite", "src:crm"]),
    ));
    no_leak(&r2, "tombstone update");
}

/// Sanity for the report: a KnowledgeObject built by hand is only data; nothing stores it
/// without a write path. (Forgery class: `discover_ontology_with` trusts tags on any slice it is
/// given, which is by design for in-memory callers.)
#[test]
fn rt19_discovery_on_hand_built_objects_is_pure() {
    let ko = KnowledgeObject::new(
        koid(19),
        meta(&["imported", "source:mongodb"]),
        SecurityDescriptor {
            owner: "x".into(),
            acl: vec![],
            classification: None,
        },
    );
    let (def, _) = discover_ontology_with(&[ko], &|_, _| false);
    assert!(def.classes.contains_key("crm:customers"));
}
