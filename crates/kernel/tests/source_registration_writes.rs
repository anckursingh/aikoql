//! AIKOQL-001: a runtime source registration is written only by the kernel's source-registry
//! writer. No ordinary write path (remember, a transaction, observe, ingest, assert, supersede,
//! merge) may create one: a forged registration would point the server at a database no admin
//! registered, past the connection test and the secret checks.

use aikoql_kernel::*;
use std::sync::Arc;

/// Spelled out, not imported: the test must name the type the server reads whatever the kernel
/// exports.
const REGISTRATION: &str = "aikoql:source-registration";

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap()
}

fn ctx(tenant: Option<&str>) -> KnowledgeContext {
    let s = Subject::with_roles("alice", &["admin"]);
    KnowledgeContext::new(match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    })
}

fn meta(ty: &str, tenant: Option<&str>) -> Metadata {
    Metadata {
        type_name: ty.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: vec![],
    }
}

fn forged() -> PropertyMap {
    use sha2::{Digest, Sha256};
    let config = serde_json::json!({
        "name": "crm", "kind": "sqlite", "url_env": "SRC_REG_TEST", "database": null,
        "tenant": null, "sample_limit": 100, "max_containers": 500,
        "timeout_secs": 15, "import_max_rows": 10000, "profile_max_bytes": 1048576,
        "exclude": {}, "reveal": {}, "admit_reserved": {},
    })
    .to_string();
    let digest = Sha256::digest(config.as_bytes());
    let fingerprint: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let mut p = PropertyMap::new();
    p.insert("name".into(), Value::Text("crm".into()));
    p.insert("kind".into(), Value::Text("sqlite".into()));
    p.insert("connection".into(), Value::Text("env:SRC_REG_TEST".into()));
    p.insert("config".into(), Value::Text(config));
    p.insert("state".into(), Value::Text("active".into()));
    p.insert("operation".into(), Value::Text("register".into()));
    p.insert("actor".into(), Value::Text("alice".into()));
    p.insert("fingerprint".into(), Value::Text(fingerprint));
    p.insert("schema_version".into(), Value::Int(1));
    p
}

fn refused<T: std::fmt::Debug>(what: &str, r: KResult<T>) {
    let msg = r.expect_err(what).to_string();
    assert!(msg.contains("ONT-GOV-009"), "{what}: {msg}");
}

#[test]
fn a_plain_write_of_a_source_registration_is_refused() {
    let k = kernel();
    for tenant in [None, Some("acme")] {
        let mut r = RememberRequest::create(ctx(tenant), meta(REGISTRATION, tenant));
        r.properties = forged();
        refused("remember a registration", k.remember(r.clone()));
        refused(
            "transact a registration",
            k.transact(vec![TransactionOp::new(ctx(tenant), r)]),
        );
    }
    let all = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), REGISTRATION)
        .unwrap();
    assert!(all.is_empty(), "nothing stored: {all:?}");
}

#[test]
fn no_other_write_path_makes_a_source_registration() {
    let k = kernel();
    let ev = || {
        vec![Evidence::new(
            "doc/forged.md",
            EvidenceMethod::HumanProvided,
        )]
    };
    let new_note = || {
        k.remember(RememberRequest::create(ctx(None), meta("Note", None)))
            .unwrap()
            .koid
    };
    let (note, other) = (new_note(), new_note());
    let mut o = ObservationRequest::new(ctx(None), REGISTRATION);
    o.properties = forged();
    o.evidence = ev();
    refused("observe", k.observe(o));
    let mut i = IngestRequest::new(ctx(None), REGISTRATION);
    i.properties = forged();
    i.evidence = ev();
    refused("ingest", k.ingest_observation(i));
    let mut a = AssertionRequest::new(ctx(None), REGISTRATION);
    a.properties = forged();
    a.evidence = ev();
    a.authority = Some("source_code".into());
    refused("assert", k.assert_knowledge(a));
    let mut s = SupersedeRequest::new(ctx(None), note, REGISTRATION);
    s.properties = forged();
    s.evidence = ev();
    refused("supersede a note with a registration", k.supersede(s));
    let mut m = MergeRequest::new(ctx(None), REGISTRATION, vec![note, other]);
    m.properties = Some(forged());
    m.evidence = ev();
    refused("merge into a registration", k.merge(m));
    // nor may an existing object be turned into one
    let head = k.get(ctx(None), &note).unwrap();
    let mut r = RememberRequest::update(ctx(None), note, meta(REGISTRATION, None));
    r.properties = forged();
    r.expected_version = Some(head.version);
    refused("retype a note into a registration", k.remember(r));
}

fn subject(tenant: Option<&str>, roles: &[&str]) -> Subject {
    let s = Subject::with_roles("alice", roles);
    match tenant {
        Some(t) => s.in_tenant(t),
        None => s,
    }
}

#[test]
fn the_source_registry_writes_one_registration_per_name_and_tenant() {
    use aikoql_kernel::knowledge::governance::{
        source_registration_koid, SOURCE_REGISTRATION_TYPE,
    };
    assert_eq!(SOURCE_REGISTRATION_TYPE, REGISTRATION);
    let k = kernel();
    let admin = subject(Some("acme"), &["admin"]);
    let first = k
        .write_source_registration(&admin, "crm", 0, forged())
        .unwrap();
    assert_eq!(first.koid, source_registration_koid(Some("acme"), "crm"));
    // a second registration of the name is refused at the name reservation.
    let again = k.write_source_registration(&admin, "crm", 0, forged());
    assert!(
        matches!(again, Err(KError::InvalidObject(ref message)) if message == "source name was registered concurrently"),
        "{again:?}"
    );
    // the same name in another tenant is another registration
    let other = k
        .write_source_registration(&subject(Some("globex"), &["admin"]), "crm", 0, forged())
        .unwrap();
    assert_ne!(other.koid, first.koid);
    let stored = k.get(ctx(Some("acme")), &first.koid).unwrap();
    assert_eq!(stored.metadata.tenant.as_deref(), Some("acme"));
    assert_eq!(stored.metadata.type_name, REGISTRATION);
    // an update is a new version against the head
    let second = k
        .write_source_registration(&admin, "crm", first.version, forged())
        .unwrap();
    assert_eq!(second.version, first.version + 1);
    // not an admin, a mismatched name, or a hostile name: refused, nothing written
    for (who, name) in [
        (subject(Some("acme"), &["developer"]), "crm2"),
        (subject(Some("acme"), &[]), "crm2"),
        (admin.clone(), "../crm"),
        (admin.clone(), ""),
    ] {
        let r = k.write_source_registration(&who, name, 0, forged());
        assert!(r.is_err(), "{name}: {r:?}");
    }
    let mut renamed = forged();
    renamed.insert("name".into(), Value::Text("other".into()));
    assert!(k
        .write_source_registration(&admin, "crm2", 0, renamed)
        .is_err());
    let all = k
        .scan_by_type(&Subject::with_roles("alice", &["admin"]), REGISTRATION)
        .unwrap();
    assert_eq!(all.len(), 2, "acme and globex only");
}

#[test]
fn a_source_registration_is_never_forgotten_retyped_or_moved_through_its_lifecycle() {
    let k = kernel();
    let admin = subject(None, &["admin"]);
    let r = k
        .write_source_registration(&admin, "crm", 0, forged())
        .unwrap();
    let koid = r.koid;
    refused(
        "tombstone",
        k.forget(ctx(None), &koid, ForgetMode::Tombstone, None, None),
    );
    refused(
        "erase",
        k.forget(ctx(None), &koid, ForgetMode::Erase, None, None),
    );
    refused(
        "erase_many",
        k.erase_many(ctx(None), &[koid])
            .into_iter()
            .next()
            .unwrap()
            .1,
    );
    refused(
        "evolve",
        k.evolve(
            ctx(None),
            &koid,
            LifecycleState::Active,
            Origin::System,
            None,
            None,
        ),
    );
    let head = k.get(ctx(None), &koid).unwrap();
    let mut w = RememberRequest::update(ctx(None), koid, head.metadata.clone());
    w.properties = head.properties.clone();
    w.expected_version = Some(head.version);
    refused("rewrite through remember", k.remember(w.clone()));
    w.metadata.type_name = "Note".into();
    refused("retype into a note", k.remember(w));
    let mut inv = InvalidationRequest::new(ctx(None), koid);
    inv.evidence = vec![Evidence::new("doc/x.md", EvidenceMethod::HumanProvided)];
    refused("invalidate", k.invalidate(inv));
    let mut s = SupersedeRequest::new(ctx(None), koid, "Note");
    s.evidence = vec![Evidence::new("doc/x.md", EvidenceMethod::HumanProvided)];
    refused("supersede", k.supersede(s));
    assert_eq!(k.get(ctx(None), &koid).unwrap(), head, "left as it was");
}
