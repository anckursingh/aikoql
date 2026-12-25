use aikoql_compiler::parser;
use aikoql_kernel::*;
use aikoql_runtime::{Interpreter, RowSet};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

struct MutatingEngine {
    inner: MemoryEngine,
    kernel: Arc<Mutex<Option<Weak<Kernel>>>>,
    scope_pages: AtomicUsize,
    mutate_on_page: usize,
    write_tenant: &'static str,
    catch_up_after_write: Mutex<Option<Weak<Kernel>>>,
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
        if prefix.starts_with(b"ttype/")
            && self.scope_pages.fetch_add(1, Ordering::SeqCst) == self.mutate_on_page
        {
            let kernel = self.kernel.lock().unwrap().as_ref().and_then(Weak::upgrade);
            if let Some(kernel) = kernel {
                note(&kernel, self.write_tenant);
                let standby = self
                    .catch_up_after_write
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade);
                if let Some(standby) = standby {
                    standby.catch_up()?;
                }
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
        scope_pages: AtomicUsize::new(0),
        mutate_on_page: 0,
        write_tenant: "acme",
        catch_up_after_write: Mutex::new(None),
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
        scope_pages: AtomicUsize::new(0),
        mutate_on_page: 0,
        write_tenant: "globex",
        catch_up_after_write: Mutex::new(None),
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

#[test]
fn standby_bounded_read_waits_for_replicated_property_policy() {
    let store = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let leader = Kernel::open(store.clone(), clock.clone(), 10).unwrap();
    let mut request = RememberRequest::create(
        Subject::new("alice"),
        Metadata {
            type_name: "Note".into(),
            tenant: Some("acme".into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    request.properties.insert("private".into(), Value::Int(123));
    leader.remember(request).unwrap();
    let standby = Kernel::open_standby(store, clock, 11).unwrap();
    let read = || {
        Interpreter::execute_bounded_read(
            &standby,
            &acme_plan(),
            3,
            Instant::now() + Duration::from_secs(5),
        )
    };
    let RowSet::Objects(before) = read().unwrap() else {
        panic!("expected objects");
    };
    assert_eq!(before[0].properties.get("private"), Some(&Value::Int(123)));

    leader
        .deploy_property_policy(
            "hide_private",
            "deny",
            "alice",
            "read",
            "Note",
            "properties",
            &Value::List(vec![Value::Text("private".into())]),
            &Subject::with_roles("root", &["admin"]).in_tenant("acme"),
        )
        .unwrap();
    assert!(matches!(read(), Err(KError::Retryable(_))));

    standby.catch_up().unwrap();
    let RowSet::Objects(after) = read().unwrap() else {
        panic!("expected objects");
    };
    assert_eq!(after.len(), 1);
    assert!(!after[0].properties.contains_key("private"));
}

#[test]
fn standby_bounded_read_cancels_when_catch_up_completes_mid_read() {
    let leader_link = Arc::new(Mutex::new(None));
    let engine = Arc::new(MutatingEngine {
        inner: MemoryEngine::new(),
        kernel: leader_link.clone(),
        scope_pages: AtomicUsize::new(0),
        mutate_on_page: 1,
        write_tenant: "globex",
        catch_up_after_write: Mutex::new(None),
    });
    let clock = Arc::new(ManualClock::new(10_000));
    let leader = Arc::new(Kernel::open(engine.clone(), clock.clone(), 12).unwrap());
    note(&leader, "acme");
    let standby = Arc::new(Kernel::open_standby(engine.clone(), clock, 13).unwrap());
    *engine.catch_up_after_write.lock().unwrap() = Some(Arc::downgrade(&standby));
    *leader_link.lock().unwrap() = Some(Arc::downgrade(&leader));
    engine.scope_pages.store(0, Ordering::SeqCst);

    let result = Interpreter::execute_bounded_read(
        &standby,
        &acme_plan(),
        3,
        Instant::now() + Duration::from_secs(5),
    );
    assert!(matches!(result, Err(KError::Cancelled)), "{result:?}");
}
