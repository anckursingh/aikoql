use aikoql_compiler::parser;
use aikoql_kernel::*;
use aikoql_runtime::{Interpreter, RowSet};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

struct MutatingEngine {
    inner: MemoryEngine,
    kernel: Arc<Mutex<Option<Weak<Kernel>>>>,
    fired: AtomicBool,
    write_tenant: &'static str,
}

impl StorageEngine for MutatingEngine {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan(prefix)
    }
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_from(prefix, start)
    }
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.inner.scan_page(prefix, after, limit)?;
        if prefix.starts_with(b"ttype/") && !self.fired.swap(true, Ordering::SeqCst) {
            let kernel = self.kernel.lock().unwrap().as_ref().and_then(Weak::upgrade);
            if let Some(kernel) = kernel {
                note(&kernel, self.write_tenant);
            }
        }
        Ok(rows)
    }
    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.inner.predecessor(prefix, at)
    }
    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        self.inner.write_batch(batch)
    }
}

fn acme_plan() -> aikoql_kernel::ir::IrPlan {
    let mut plan = parser::compile_with_subject("MATCH Note RETURN *", "alice").unwrap();
    if let Some(aikoql_kernel::ir::IrOp::Scan { tenant, .. }) = plan.operators.first_mut() {
        *tenant = Some("acme".into());
    } else {
        panic!("expected scan");
    }
    plan
}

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
    let plan = acme_plan();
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

#[test]
fn concurrent_write_during_bounded_scan_is_refused() {
    let link = Arc::new(Mutex::new(None));
    let engine = MutatingEngine {
        inner: MemoryEngine::new(),
        kernel: link.clone(),
        fired: AtomicBool::new(false),
        write_tenant: "acme",
    };
    let kernel =
        Arc::new(Kernel::open(Arc::new(engine), Arc::new(ManualClock::new(10_000)), 8).unwrap());
    note(&kernel, "acme");
    *link.lock().unwrap() = Some(Arc::downgrade(&kernel));
    let result = Interpreter::execute_bounded_read(
        &kernel,
        &acme_plan(),
        3,
        Instant::now() + Duration::from_secs(5),
    );
    assert!(matches!(result, Err(KError::Cancelled)), "{result:?}");
}

#[test]
fn another_tenants_concurrent_write_does_not_cancel_bounded_read() {
    let link = Arc::new(Mutex::new(None));
    let engine = MutatingEngine {
        inner: MemoryEngine::new(),
        kernel: link.clone(),
        fired: AtomicBool::new(false),
        write_tenant: "globex",
    };
    let kernel =
        Arc::new(Kernel::open(Arc::new(engine), Arc::new(ManualClock::new(10_000)), 9).unwrap());
    note(&kernel, "acme");
    *link.lock().unwrap() = Some(Arc::downgrade(&kernel));
    let result = Interpreter::execute_bounded_read(
        &kernel,
        &acme_plan(),
        3,
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    let RowSet::Objects(objects) = result else {
        panic!("expected objects")
    };
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].metadata.tenant.as_deref(), Some("acme"));
}
