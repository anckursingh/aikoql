//! A transaction keeps the epistemic baseline a single write keeps: a create gets the defaults
//! its origin implies, an update that does not restate them keeps them, and no caller mints them.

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

fn ctx() -> KnowledgeContext {
    KnowledgeContext::new(Subject::with_roles("alice", &["admin"]))
}

fn note(n: i64) -> RememberRequest {
    let mut r = RememberRequest::create(
        ctx(),
        Metadata {
            type_name: "note".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    r.properties.insert("n".into(), Value::Int(n));
    r
}

const BASELINE: [&str; 3] = [KnowledgeObject::EXT_EPISTEMIC_STATUS, "authority", "scope"];

fn baseline(ko: &KnowledgeObject) -> Vec<Option<Value>> {
    BASELINE
        .iter()
        .map(|k| ko.extensions.get(*k).cloned())
        .collect()
}

#[test]
fn a_transaction_stamps_and_keeps_the_epistemic_baseline() {
    let k = kernel();
    for origin in [Origin::Human, Origin::Reason, Origin::System] {
        let mut single = note(1);
        single.origin = origin.clone();
        let single = k.get(ctx(), &k.remember(single).unwrap().koid).unwrap();
        let mut op = note(1);
        op.origin = origin.clone();
        let id = k.transact(vec![TransactionOp::new(ctx(), op)]).unwrap()[0].koid;
        let created = k.get(ctx(), &id).unwrap();
        assert_eq!(baseline(&created), baseline(&single), "{origin:?}: create");
        assert!(baseline(&created).iter().all(Option::is_some), "{origin:?}");

        let mut update = RememberRequest::update(ctx(), id, created.metadata.clone());
        update.properties.insert("n".into(), Value::Int(2));
        k.transact(vec![TransactionOp::new(ctx(), update)]).unwrap();
        let updated = k.get(ctx(), &id).unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(baseline(&updated), baseline(&created), "{origin:?}: update");
    }
}

#[test]
fn a_transaction_caller_cannot_mint_kernel_managed_keys() {
    let k = kernel();
    let before = k.journal_head().unwrap();
    for key in BASELINE {
        let mut op = note(1);
        op.extensions
            .insert(key.into(), Value::Text("human_approved".into()));
        let e = k
            .transact(vec![TransactionOp::new(ctx(), op)])
            .expect_err(key)
            .to_string();
        assert!(e.contains("kernel-managed"), "{key}: {e}");
    }
    assert_eq!(k.journal_head().unwrap(), before, "a refused write landed");
}
