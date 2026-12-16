//! Structural PR15 interchange measurements; no wall-clock threshold.

use aikoql_ingestion::interchange::{self, ossie, Format};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountedSystem;
static ALLOCATION_CALLS: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static ALLOCATOR: CountedSystem = CountedSystem;

unsafe impl GlobalAlloc for CountedSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOCATION_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK_LIVE_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }
    unsafe fn realloc(&self, ptr: *mut u8, old: Layout, new: usize) -> *mut u8 {
        let next = unsafe { System.realloc(ptr, old, new) };
        if !next.is_null() {
            ALLOCATION_CALLS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(new, Ordering::Relaxed);
            if new >= old.size() {
                let live =
                    LIVE_BYTES.fetch_add(new - old.size(), Ordering::Relaxed) + new - old.size();
                PEAK_LIVE_BYTES.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(old.size() - new, Ordering::Relaxed);
            }
        }
        next
    }
}

#[test]
fn interchange_structural_scale_and_refusal() {
    for fields in [10, 100, 1_000] {
        let document = serde_json::json!({
            "version": "0.3.0.dev0", "name": "scale",
            "datasets": [{"name": "facts", "source": "facts",
                "fields": (0..fields).map(|index| serde_json::json!({
                    "name": format!("p{index}"),
                    "expression": {"sql": format!("\"p{index}\"")},
                    "datatype": "Integer"
                })).collect::<Vec<_>>()}]
        })
        .to_string();
        let bindings = BTreeMap::from([("facts".into(), "source".into())]);
        let before_calls = ALLOCATION_CALLS.load(Ordering::Relaxed);
        let before_bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let before_live = LIVE_BYTES.load(Ordering::Relaxed);
        PEAK_LIVE_BYTES.store(before_live, Ordering::Relaxed);
        let parsed = interchange::preflight_import(Format::Ossie03, &document).unwrap();
        let imported = ossie::import(&parsed, &bindings, false, false).unwrap();
        let exported = ossie::export(&imported.definition.to_property_map(), false, false).unwrap();
        let allocation_calls = ALLOCATION_CALLS.load(Ordering::Relaxed) - before_calls;
        let allocated_bytes = ALLOCATED_BYTES.load(Ordering::Relaxed) - before_bytes;
        let peak_live_bytes = PEAK_LIVE_BYTES
            .load(Ordering::Relaxed)
            .saturating_sub(before_live);
        let output_bytes = exported.document.to_string().len();
        assert_eq!(imported.definition.property_defs.len(), fields);
        assert!(output_bytes <= interchange::MAX_OUTPUT_BYTES);
        println!("{{\"fields\":{fields},\"input_bytes\":{},\"constructs\":{},\"allocation_calls\":{allocation_calls},\"allocated_bytes\":{allocated_bytes},\"peak_live_bytes\":{peak_live_bytes},\"output_bytes\":{output_bytes}}}",
            document.len(), imported.report.losses.len());
    }
    let oversized = "x".repeat(10_000_001);
    let error = interchange::preflight_import(Format::Ossie03, &oversized)
        .err()
        .unwrap();
    assert_eq!(error.code, "INTERCHANGE_DOCUMENT_TOO_LARGE");
    println!(
        "{{\"refusal_input_bytes\":{},\"reason_code\":\"{}\"}}",
        oversized.len(),
        error.code
    );
}
