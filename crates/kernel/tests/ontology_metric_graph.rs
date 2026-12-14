//! Graph checks: metrics never refer to themselves through other metrics, dimension hierarchies
//! are acyclic, every metric's lineage is computed down to the properties it reads, and none of
//! this recurses, so a ten-thousand-metric chain checks on a small stack.

mod ontology_shop;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp};
use aikoql_kernel::{Aggregation, DimensionLevel, MetricExpr, OntologyDef};
use ontology_shop::*;
use std::collections::BTreeSet;

fn mref(id: &str) -> MetricExpr {
    MetricExpr::Metric(id.into())
}

fn derived(id: &str, e: MetricExpr) -> aikoql_kernel::MetricDef {
    metric(id, e, Aggregation::Derived)
}

fn at(code: &str, section: &str, i: usize) -> (String, String, Option<usize>) {
    (code.into(), section.into(), Some(i))
}

#[test]
fn cycle_rejected() {
    let mut def = shop();
    def.metrics.push(derived("a", mref("b")));
    def.metrics.push(derived("b", mref("a")));
    def.metrics.push(derived("c", mref("c")));
    def.metrics.push(derived("d", mref("a")));
    let f = found(&def);
    for i in [3, 4, 5, 6] {
        assert!(f.contains(&at("ONT-GRAPH-001", "metrics", i)), "{i}: {f:?}");
    }
    for i in [0, 1, 2] {
        assert!(
            !f.iter().any(|(_, s, x)| s == "metrics" && *x == Some(i)),
            "{f:?}"
        );
    }
    assert!(OntologyDef::from_property_map(&def.to_property_map()).is_err());
}

#[test]
fn dimension_hierarchy_cycle_rejected() {
    let level = |name: &str, parent: Option<&str>| DimensionLevel {
        name: name.into(),
        property: pref("Order", "placed_at"),
        parent: parent.map(Into::into),
    };
    let with_levels = |levels: Vec<DimensionLevel>| {
        let mut def = shop();
        def.dimensions[0].levels = levels;
        found(&def)
    };
    let ok = vec![
        level("day", Some("month")),
        level("month", Some("year")),
        level("year", None),
    ];
    assert_eq!(with_levels(ok), vec![]);
    let g = at("ONT-GRAPH-002", "dimensions", 0);
    let cyclic = vec![
        level("day", Some("month")),
        level("month", Some("year")),
        level("year", Some("day")),
    ];
    assert!(with_levels(cyclic).contains(&g));
    assert!(with_levels(vec![level("day", Some("day"))]).contains(&g));
    assert!(with_levels(vec![level("day", Some("week"))]).contains(&g));
    assert!(with_levels(vec![level("day", None), level("day", None)]).contains(&g));
}

#[test]
fn every_dependency_has_lineage() {
    let def = shop();
    let aov = def.lineage("aov").expect("aov has lineage");
    let props: BTreeSet<(String, String)> = [("Order", "amount"), ("Order", "status")]
        .iter()
        .map(|(c, p)| (c.to_string(), p.to_string()))
        .collect();
    assert_eq!(aov.properties, props);
    let metrics: BTreeSet<String> = ["revenue", "order_count"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(aov.metrics, metrics);
    assert_eq!(def.lineage("revenue").unwrap().metrics, BTreeSet::new());
    assert_eq!(def.lineage("nope"), None);
    // every metric has lineage, and every element of it is defined
    for m in &def.metrics {
        let l = def.lineage(&m.id).expect("lineage");
        for (c, p) in &l.properties {
            assert!(def.classes[c].properties.contains(p));
        }
        for m in &l.metrics {
            assert!(def.metrics.iter().any(|x| &x.id == m));
        }
    }
    // a filter's properties are lineage too
    let mut def = shop();
    def.metrics[0].filters = vec![MetricExpr::Compare {
        op: aikoql_kernel::knowledge::metric::CmpOp::Eq,
        left: Box::new(prop("Order", "status")),
        right: Box::new(lit(aikoql_kernel::knowledge::metric::Literal::Text(
            "paid".into(),
        ))),
    }];
    assert!(def
        .lineage("revenue")
        .unwrap()
        .properties
        .contains(&("Order".to_string(), "status".to_string())));
}

fn chain(n: usize, closed: bool) -> OntologyDef {
    let mut def = shop();
    def.metrics.push(metric(
        "m0",
        agg(AggFunc::Sum, prop("Order", "amount")),
        Aggregation::Additive,
    ));
    for i in 1..n {
        let e = MetricExpr::Arith {
            op: ArithOp::Add,
            left: Box::new(mref(&format!("m{}", i - 1))),
            right: Box::new(mref("revenue")),
        };
        def.metrics.push(derived(&format!("m{i}"), e));
    }
    if closed {
        def.metrics[3].expression = mref(&format!("m{}", n - 1));
        def.metrics[3].aggregation = Some(Aggregation::Derived);
    }
    def
}

/// Run `f` on a thread with a stack too small for any per-metric recursion over the chain.
fn small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .expect("no stack overflow")
}

#[test]
fn a_long_chain_checks_without_recursion() {
    let n = 10_000;
    let (clean, types, lineage) = small_stack(move || {
        let def = chain(n, false);
        (
            // only the nesting bound (ONT-GRAPH-003, red team F4) refuses the chain's deep end
            def.diagnostics()
                .iter()
                .all(|d| d.to_string().contains("ONT-GRAPH-003")),
            def.metric_types().len(),
            def.lineage(&format!("m{}", n - 1)).map(|l| l.metrics.len()),
        )
    });
    assert!(clean);
    assert_eq!(types, 3 + n);
    assert_eq!(lineage, Some(n));
    let cyclic = small_stack(move || chain(n, true).diagnostics().len());
    assert_eq!(
        cyclic, n,
        "every metric of the closed chain is on the cycle"
    );
}

/// Which metrics read a property, found in one pass: each metric's own reads are asked about
/// once, however long the chains of references through them.
#[test]
fn metrics_reading_asks_about_each_read_once() {
    let n = 2_000;
    let mut def = shop();
    def.metrics.clear();
    def.metrics.push(metric(
        "m0",
        agg(AggFunc::Sum, prop("Order", "p0")),
        Aggregation::Additive,
    ));
    for i in 1..n {
        let e = MetricExpr::Arith {
            op: ArithOp::Add,
            left: Box::new(mref(&format!("m{}", i - 1))),
            right: Box::new(agg(AggFunc::Sum, prop("Order", &format!("p{i}")))),
        };
        def.metrics.push(derived(&format!("m{i}"), e));
    }
    let mut asked = 0usize;
    let found = def
        .metrics_reading(|_, p| {
            asked += 1;
            Ok::<_, ()>(p == "p0")
        })
        .unwrap();
    assert_eq!(found, (0..n).collect(), "every metric reaches p0");
    assert!(asked <= n, "asked {asked} times for {n} direct reads");
    let mut asked = 0usize;
    let found = def
        .metrics_reading(|_, p| {
            asked += 1;
            Ok::<_, ()>(p == "nothing")
        })
        .unwrap();
    assert!(found.is_empty());
    assert!(asked <= n, "asked {asked} times for {n} direct reads");
    // an error from `hit` is returned
    assert_eq!(def.metrics_reading(|_, _| Err::<bool, _>("no")), Err("no"));
}

/// Seeded random graphs, with cycles, repeated ids and references to missing metrics: the
/// metrics found are exactly those whose lineage reads an accepted property.
#[test]
fn metrics_reading_agrees_with_lineage() {
    let mut seed: u64 = 0x5EED_0F0A;
    let mut next = move |m: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % m
    };
    for _ in 0..500 {
        let n = 1 + next(25) as usize;
        let mut def = shop();
        def.metrics.clear();
        let leaf = |next: &mut dyn FnMut(u64) -> u64| {
            if next(2) == 0 {
                mref(&format!("m{}", next(n as u64 + 3)))
            } else {
                agg(AggFunc::Sum, prop("Order", &format!("p{}", next(8))))
            }
        };
        for i in 0..n {
            let mut e = leaf(&mut next);
            for _ in 0..next(4) {
                e = MetricExpr::Arith {
                    op: ArithOp::Add,
                    left: Box::new(e),
                    right: Box::new(leaf(&mut next)),
                };
            }
            let id = if next(6) == 0 {
                format!("m{}", next(n as u64))
            } else {
                format!("m{i}")
            };
            let mut m = derived(&id, e);
            if next(5) == 0 {
                m.filters = vec![leaf(&mut next)];
            }
            def.metrics.push(m);
        }
        let hidden = format!("p{}", next(8));
        let found = def
            .metrics_reading(|_, p| Ok::<_, ()>(p == hidden))
            .unwrap();
        let expected: BTreeSet<usize> = (0..n)
            .filter(|&i| {
                def.lineage(&def.metrics[i].id)
                    .is_some_and(|l| l.properties.iter().any(|(_, p)| *p == hidden))
            })
            .collect();
        assert_eq!(found, expected, "{:?}", def.metrics);
    }
}
