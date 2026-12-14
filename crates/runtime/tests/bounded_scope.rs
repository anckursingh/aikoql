use aikoql_compiler::parser;
use aikoql_kernel::*;
use aikoql_runtime::{Interpreter, RowSet};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn note(kernel: &Kernel, tenant: &str) {
    kernel
        .remember(RememberRequest::create(
            Subject::new("alice"),
            Metadata {
                type_name: "Note".into(),
                tenant: Some(tenant.into()),
                schema_version: 1,
                tags: vec![],
            },
        ))
        .unwrap();
}

#[test]
fn another_tenants_rows_do_not_exhaust_a_bounded_read() {
    let kernel = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        7,
    )
    .unwrap();
    note(&kernel, "acme");
    for _ in 0..10 {
        note(&kernel, "globex");
    }
    let mut plan = parser::compile_with_subject("MATCH Note RETURN *", "alice").unwrap();
    if let Some(aikoql_kernel::ir::IrOp::Scan { tenant, .. }) = plan.operators.first_mut() {
        *tenant = Some("acme".into());
    } else {
        panic!("expected scan");
    }
    let rows = Interpreter::execute_bounded_read(
        &kernel,
        &plan,
        2,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    let RowSet::Objects(objects) = rows else {
        panic!("expected objects")
    };
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].metadata.tenant.as_deref(), Some("acme"));
}
