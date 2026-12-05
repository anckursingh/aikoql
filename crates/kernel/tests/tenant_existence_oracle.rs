//! Out of a caller's tenant, an object reads exactly like an id that was never stored. Imported
//! rows have ids derived from their source, container and key, which another tenant can compute;
//! a different answer for "exists elsewhere" would tell it which rows exist.

use aikoql_kernel::*;
use std::sync::Arc;

fn kernel() -> Kernel {
    Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap()
}

fn in_tenant(t: &str) -> KnowledgeContext {
    KnowledgeContext::new(Subject::with_roles("alice", &["admin"]).in_tenant(t))
}

/// The answer a caller gets, without the id it named.
fn answer(r: KResult<KnowledgeObject>) -> String {
    match r {
        Ok(_) => "found".into(),
        Err(KError::NotFound(_)) => "not found".into(),
        Err(e) => format!("{e:?}")
            .split('(')
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

#[test]
fn another_tenants_object_reads_like_one_never_stored() {
    let k = kernel();
    let row = KOID([7; 16]);
    let mut r = RememberRequest::create(
        in_tenant("acme"),
        Metadata {
            type_name: "Customer".into(),
            tenant: Some("acme".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    r.koid = Some(row);
    r.properties
        .insert("email".into(), Value::Text("a@x.test".into()));
    k.remember(r).unwrap();
    assert_eq!(answer(k.get(in_tenant("acme"), &row)), "found");
    let never = KOID([8; 16]);
    for reader in [
        in_tenant("globex"),
        KnowledgeContext::new(Subject::with_roles("bob", &["reader"])),
    ] {
        assert_eq!(
            answer(k.get(reader.clone(), &row)),
            answer(k.get(reader, &never)),
        );
    }
}
