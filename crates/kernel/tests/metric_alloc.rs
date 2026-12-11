//! PR #74 review follow-up: an ordinary aggregate keeps no copy of its group's values. The group
//! is already in memory (the caller passes it); MIN, MAX and the exact sums fold as they read, so
//! the evaluation's own peak grows only by a pointer a row (the rows its filters kept). One test in this binary: the
//! counting allocator sees every thread of the process.

mod ontology_shop;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use aikoql_kernel::knowledge::metric::AggFunc;
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, MetricRow};
use aikoql_kernel::{Aggregation, OnEmpty, PropertyMap, Value};
use ontology_shop::{agg, class, metric, prop, shop};

struct Peak;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let now = LIVE.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static A: Peak = Peak;

/// The bytes `evaluate` holds at its peak above what was live before it.
fn peak_of(func: AggFunc, property: &str, rows: &[MetricRow]) -> usize {
    let mut def = shop();
    class(&mut def, "Tmp", &[("note", "Text")]);
    def.classes.remove("Tmp");
    def.classes
        .get_mut("Order")
        .unwrap()
        .properties
        .push("note".into());
    let mut m = metric(
        "m",
        agg(func, prop("Order", property)),
        Aggregation::NonAdditive,
    );
    m.on_empty = Some(OnEmpty::Null); // a text MIN has no zero
    def.metrics.push(m);
    let env = EvalEnv::default();
    let base = LIVE.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    evaluate(&def, "m", rows, &env).expect("evaluates");
    PEAK.load(Ordering::Relaxed) - base
}

fn rows(n: usize, f: impl Fn(usize) -> (&'static str, Value)) -> Vec<MetricRow> {
    (0..n)
        .map(|i| {
            let (k, v) = f(i);
            let mut order = PropertyMap::new();
            order.insert(k.to_string(), v);
            MetricRow::from([("Order".to_string(), order)])
        })
        .collect()
}

#[test]
fn an_ordinary_aggregate_holds_no_copy_of_its_group() {
    let text = |i: usize| {
        (
            "note",
            Value::Text(format!("note number {i:08} with some padding")),
        )
    };
    let int = |i: usize| ("quantity", Value::Int(i as i64));
    let amount = |i: usize| ("amount", Value::Text(format!("{}.25", i % 1000)));
    for (func, property, make) in [
        (
            AggFunc::Min,
            "note",
            &text as &dyn Fn(usize) -> (&'static str, Value),
        ),
        (AggFunc::Max, "note", &text),
        (AggFunc::Sum, "quantity", &int),
        (AggFunc::Avg, "quantity", &int),
        (AggFunc::Sum, "amount", &amount),
    ] {
        let small = peak_of(func, property, &rows(2_000, make));
        let large = peak_of(func, property, &rows(8_000, make));
        // a held copy grows four-fold; a fold grows only by the pointer a row keeps in the list
        // of rows that passed the metric's filters (slack for one value)
        let refs = 6_000 * std::mem::size_of::<&MetricRow>();
        assert!(
            large < small + refs + 4_096,
            "{func:?} over {property}: peak {small} bytes for 2 000 rows, {large} for 8 000"
        );
    }
}
