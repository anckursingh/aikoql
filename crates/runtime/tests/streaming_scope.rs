//! PR 11 wave 3: the streaming scan walks the subject's part of the type index: a tenant's own
//! entries, never another tenant's, so what it examines depends on that tenant's data alone.

use aikoql_kernel::*;
use aikoql_runtime::streaming::{CancellationToken, PhysicalOperator, ScanOperator};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

/// A memory engine that counts the type-index entries whole-prefix scans hand out.
struct Counting {
    inner: MemoryEngine,
    scanned: Arc<AtomicU64>,
}

impl StorageEngine for Counting {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.inner.scan(prefix)?;
        if prefix.starts_with(b"type/") || prefix.starts_with(b"ttype/") {
            self.scanned.fetch_add(rows.len() as u64, SeqCst);
        }
        Ok(rows)
    }
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_from(prefix, start)
    }
    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.inner.predecessor(prefix, at)
    }
    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        self.inner.write_batch(batch)
    }
}

fn note(k: &Kernel, tenant: &str) {
    let req = RememberRequest::create(
        Subject::new("alice"),
        Metadata {
            type_name: "note".into(),
            tenant: Some(tenant.into()),
            schema_version: 1,
            tags: vec![],
        },
    );
    k.remember(req).unwrap();
}

#[test]
fn a_streaming_scan_examines_only_the_subject_s_tenant_entries() {
    let scanned = Arc::new(AtomicU64::new(0));
    let engine = Counting {
        inner: MemoryEngine::new(),
        scanned: scanned.clone(),
    };
    let k = Kernel::open(Arc::new(engine), Arc::new(ManualClock::new(10_000)), 7).unwrap();
    for _ in 0..3 {
        note(&k, "acme");
    }
    for _ in 0..200 {
        note(&k, "globex");
    }
    let mut scan = ScanOperator::new(
        &k,
        Subject::new("alice").in_tenant("acme"),
        "note",
        16,
        CancellationToken::new(),
    );
    let before = scanned.load(SeqCst);
    scan.open().unwrap();
    assert_eq!(
        scanned.load(SeqCst) - before,
        3,
        "another tenant's entries were examined"
    );
    let mut rows = 0;
    while let Some(batch) = scan.next_batch().unwrap() {
        assert!(batch
            .iter()
            .all(|o| o.metadata.tenant.as_deref() == Some("acme")));
        rows += batch.len();
    }
    assert_eq!(rows, 3);
}
