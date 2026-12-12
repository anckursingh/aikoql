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
    let mut p = PropertyMap::new();
    p.insert("name".into(), Value::Text("crm".into()));
    p.insert("kind".into(), Value::Text("sqlite".into()));
    p.insert("connection".into(), Value::Text("env:PATH".into()));
    p.insert("state".into(), Value::Text("active".into()));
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
