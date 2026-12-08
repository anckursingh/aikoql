//! Seeded fuzz of metric expressions: any expression over the shop's vocabulary checks without a
//! panic, gives the same findings every time and after a save, and a single unresolved leaf is
//! always reported as unresolved. An expression built in memory, past the depth a stored one may
//! have, is refused without recursing.

mod ontology_shop;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, CmpOp, Literal, MAX_EXPR_DEPTH};
use aikoql_kernel::{Aggregation, MetricExpr, OntologyDef};
use ontology_shop::*;

/// xorshift64*: the same seed gives the same expressions on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

const PROPS: &[(&str, &str)] = &[
    ("Order", "amount"),
    ("Order", "quantity"),
    ("Order", "status"),
    ("Order", "placed_at"),
    ("Customer", "region"),
];
const FUNCS: &[&str] = &["cast", "time_bucket", "convert_currency", "exec"];

fn literal(r: &mut Rng) -> MetricExpr {
    let value = match r.below(7) {
        0 => Literal::Null,
        1 => Literal::Bool(r.below(2) == 0),
        2 => Literal::Int(r.below(1000) as i64 - 500),
        3 => Literal::Decimal(format!("{}.{:02}", r.below(100), r.below(100))),
        4 => Literal::Text("CANARY-f00d".into()),
        5 => Literal::Date("2026-12-08".into()),
        _ => Literal::Timestamp("2026-12-08T10:00:00Z".into()),
    };
    MetricExpr::Literal {
        value,
        unit: (r.below(5) == 0).then(|| "kg".into()),
        currency: (r.below(5) == 0).then(|| "EUR".into()),
    }
}

fn expr(r: &mut Rng, depth: usize) -> MetricExpr {
    let leaf = depth == 0 || r.below(4) == 0;
    if leaf {
        return match r.below(3) {
            0 => {
                let (c, p) = *r.pick(PROPS);
                prop(c, p)
            }
            1 => literal(r),
            _ => MetricExpr::Metric(r.pick(&["revenue", "order_count", "nope"]).to_string()),
        };
    }
    let d = depth - 1;
    let b = |r: &mut Rng| Box::new(expr(r, d));
    match r.below(8) {
        0 => MetricExpr::Arith {
            op: *r.pick(&[ArithOp::Add, ArithOp::Sub, ArithOp::Mul, ArithOp::Div]),
            left: b(r),
            right: b(r),
        },
        1 => MetricExpr::Compare {
            op: *r.pick(&[CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Ge]),
            left: b(r),
            right: b(r),
        },
        2 => MetricExpr::And((0..r.below(3)).map(|_| expr(r, d)).collect()),
        3 => MetricExpr::Or((0..r.below(3)).map(|_| expr(r, d)).collect()),
        4 => MetricExpr::Not(b(r)),
        5 => MetricExpr::If {
            cond: b(r),
            then: b(r),
            otherwise: b(r),
        },
        6 => MetricExpr::Agg {
            func: *r.pick(&[
                AggFunc::Sum,
                AggFunc::Count,
                AggFunc::CountDistinct,
                AggFunc::Min,
                AggFunc::Max,
                AggFunc::Avg,
            ]),
            arg: b(r),
            filter: (r.below(3) == 0).then(|| b(r)),
        },
        _ => MetricExpr::Call {
            function: r.pick(FUNCS).to_string(),
            args: (0..r.below(4)).map(|_| expr(r, d)).collect(),
        },
    }
}

/// The shop with one fuzzed metric appended; returns its index.
fn fuzzed(seed: u64) -> (OntologyDef, usize) {
    let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut def = shop();
    let aggregation = r
        .pick(&[
            Aggregation::Additive,
            Aggregation::NonAdditive,
            Aggregation::Derived,
        ])
        .clone();
    def.metrics
        .push(metric("probe", expr(&mut r, 6), aggregation));
    let i = def.metrics.len() - 1;
    (def, i)
}

fn codes_at(def: &OntologyDef, i: usize) -> Vec<String> {
    found(def)
        .into_iter()
        .filter(|(_, s, x)| s == "metrics" && *x == Some(i))
        .map(|(c, _, _)| c)
        .collect()
}

#[test]
fn fuzzed_expressions_check_deterministically_and_survive_a_save() {
    for seed in 0..2000 {
        let (def, i) = fuzzed(seed);
        let first = def.diagnostics();
        assert_eq!(first, def.diagnostics(), "seed {seed}: not deterministic");
        // findings never echo a literal
        for d in &first {
            assert!(!d.to_string().contains("CANARY"), "seed {seed}: {d}");
        }
        // a save keeps the expression and its findings, or is refused with a code the findings
        // already named on the probe
        match OntologyDef::decode(&def.to_property_map()) {
            Ok(back) => assert_eq!(back.diagnostics(), first, "seed {seed}: changed by a save"),
            Err(e) => {
                let e = e.to_string();
                let named = codes_at(&def, i).iter().any(|c| e.contains(c.as_str()));
                assert!(
                    named,
                    "seed {seed}: refused with {e}, found {:?}",
                    codes_at(&def, i)
                );
            }
        }
        // the shop's own metrics are untouched by the probe
        for (j, _) in def.metrics.iter().enumerate().take(i) {
            assert!(
                codes_at(&def, j).iter().all(|c| c == "ONT-GRAPH-001"),
                "seed {seed}: metric {j} {:?}",
                codes_at(&def, j)
            );
        }
        let _ = def.metric_types();
        let _ = def.lineage("probe");
    }
}

/// Replace every property leaf with one the ontology does not define.
fn unresolve(e: &mut MetricExpr) -> bool {
    let mut changed = false;
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        match n {
            MetricExpr::Property { property, .. } => {
                *property = "missing_prop".into();
                changed = true;
            }
            MetricExpr::Literal { .. } | MetricExpr::Metric(_) => {}
            MetricExpr::Arith { left, right, .. } | MetricExpr::Compare { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            MetricExpr::And(xs) | MetricExpr::Or(xs) => stack.extend(xs.iter_mut()),
            MetricExpr::Not(x) => stack.push(x),
            MetricExpr::If {
                cond,
                then,
                otherwise,
            } => {
                stack.push(cond);
                stack.push(then);
                stack.push(otherwise);
            }
            MetricExpr::Agg { arg, filter, .. } => {
                stack.push(arg);
                if let Some(f) = filter {
                    stack.push(f);
                }
            }
            MetricExpr::Call { args, .. } => stack.extend(args.iter_mut()),
        }
    }
    changed
}

#[test]
fn an_unresolved_leaf_is_always_reported_as_unresolved() {
    let mut checked = 0;
    for seed in 0..2000 {
        let (mut def, i) = fuzzed(seed);
        if !unresolve(&mut def.metrics[i].expression) {
            continue;
        }
        checked += 1;
        assert!(
            codes_at(&def, i).contains(&"ONT-STRUCT-007".to_string()),
            "seed {seed}: {:?}",
            codes_at(&def, i)
        );
    }
    assert!(
        checked > 500,
        "too few expressions had a property: {checked}"
    );
}

#[test]
fn a_stored_timestamp_with_a_multibyte_character_is_refused_not_a_panic() {
    // the offset is the last six bytes: these put a character across that cut, or around it
    for s in [
        "2024-01-01Té12345",
        "2024-01-01T00:00:00é00:0",
        "2024-01-01T00:00:0€00:00",
        "2024-01-01T€€€",
    ] {
        let mut def = shop();
        let filter = MetricExpr::Compare {
            op: CmpOp::Ge,
            left: Box::new(prop("Order", "placed_at")),
            right: Box::new(lit(Literal::Timestamp(s.into()))),
        };
        let e = MetricExpr::Agg {
            func: AggFunc::Count,
            arg: Box::new(prop("Order", "amount")),
            filter: Some(Box::new(filter)),
        };
        def.metrics.push(metric("since", e, Aggregation::Additive));
        let props = def.to_property_map();
        let out = std::panic::catch_unwind(|| OntologyDef::decode(&props).is_err());
        assert_eq!(
            out.ok(),
            Some(true),
            "{s:?} must be refused without a panic"
        );
    }
}

/// Run `f` on a thread whose stack holds no recursion over a deep expression.
fn small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .expect("no stack overflow")
}

#[test]
fn an_expression_built_past_the_depth_cap_is_refused_without_recursing() {
    let out = small_stack(|| {
        let mut e = agg(AggFunc::Sum, prop("Order", "amount"));
        for _ in 0..100_000 {
            e = MetricExpr::Arith {
                op: ArithOp::Add,
                left: Box::new(e),
                right: Box::new(lit(Literal::Int(1))),
            };
        }
        let mut def = shop();
        def.metrics.push(metric("deep", e, Aggregation::Additive));
        let i = def.metrics.len() - 1;
        let codes = codes_at(&def, i);
        let typed = def.metric_types().contains_key("deep");
        let lineage = def.lineage("deep").map(|l| l.properties.len());
        // the tree is dropped by recursion in std's Box; keep it out of this test's stack
        std::mem::forget(def);
        (codes, typed, lineage)
    });
    // (a sum plus constants is also not additive: that finding is made without recursion too)
    assert!(out.0.contains(&"ONT-STRUCT-004".to_string()), "{:?}", out.0);
    assert!(!out.1, "an over-deep metric is not typed");
    assert_eq!(out.2, Some(1), "lineage still walks it, iteratively");
    // one past the cap is refused too; at the cap it is not
    let at_cap = |depth: usize| {
        let mut e = prop("Order", "quantity");
        for _ in 1..depth {
            e = MetricExpr::Not(Box::new(e));
        }
        let mut def = shop();
        def.metrics.push(metric("d", e, Aggregation::NonAdditive));
        let i = def.metrics.len() - 1;
        codes_at(&def, i).contains(&"ONT-STRUCT-004".to_string())
    };
    assert!(!at_cap(MAX_EXPR_DEPTH));
    assert!(at_cap(MAX_EXPR_DEPTH + 1));
}
