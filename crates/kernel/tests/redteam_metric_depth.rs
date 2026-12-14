//! RED TEAM (PR #78 at 06367e7f): a long chain of derived metrics through the kernel's public
//! API. Alone in its file: a stack overflow aborts the whole test binary.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
use aikoql_kernel::knowledge::metric_plan::{plan, Question};
use aikoql_kernel::metric_exec::{query, Context, Limits};
use aikoql_kernel::*;
use ontology_shop::{agg, lit, metric, prop, shop_b};
use std::sync::Arc;

/// `c0` counts orders and each `c{i}` is `c{i-1} + 1`: a chain `n` metrics deep.
fn chain(n: usize) -> OntologyDef {
    let mut d = shop_b();
    let mut m = metric(
        "c0",
        agg(AggFunc::Count, prop("Order", "status")),
        Aggregation::Additive,
    );
    m.status = DefinitionStatus::Published;
    m.time = ontology_shop::timed("Order", "placed_at");
    d.metrics.push(m);
    for i in 1..=n {
        let mut m = metric(
            &format!("c{i}"),
            MetricExpr::Arith {
                op: ArithOp::Add,
                left: Box::new(MetricExpr::Metric(format!("c{}", i - 1))),
                right: Box::new(lit(Literal::Int(1))),
            },
            Aggregation::Derived,
        );
        m.status = DefinitionStatus::Published;
        m.on_empty = Some(OnEmpty::Zero);
        d.metrics.push(m);
    }
    d
}

fn ask_chain(n: usize) -> (u128, u128, Result<String, String>) {
    let d = chain(n);
    let q = Question {
        metric: format!("c{n}"),
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let p = plan(&d, &q);
    let plan_ms = t.elapsed().as_millis();
    let k = Kernel::open(
        Arc::new(MemoryEngine::new()),
        Arc::new(ManualClock::new(10_000)),
        0xC0FFEE,
    )
    .unwrap();
    let mut req = RememberRequest::create(
        Subject::new("alice"),
        Metadata {
            type_name: "shop:order".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties
        .insert("status".into(), Value::Text("paid".into()));
    req.properties.insert(
        "placed_at".into(),
        Value::Text("2026-01-02T00:00:00Z".into()),
    );
    k.remember(req).unwrap();
    let ctx = Context {
        limits: Limits {
            deadline_ms: Some(1_000),
            ..Default::default()
        },
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let r = query(&k, &Subject::new("alice"), None, &d, &q, &ctx);
    let query_ms = t.elapsed().as_millis();
    drop(p);
    (
        plan_ms,
        query_ms,
        r.map(|a| format!("{:?}", a.groups.first().map(|g| g.value.to_string())))
            .map_err(|e| e.code().to_string()),
    )
}

/// Control: a chain 50 deep answers 1 + 50.
#[test]
fn rt_a_short_derived_chain_answers() {
    let (_, _, r) = ask_chain(50);
    assert_eq!(r, Ok("Some(\"51\")".to_string()));
}

/// REDTEAM FAIL — class 5 (bounded before budget). Measured at 06367e7f (debug build): `plan()`
/// alone overflows a 2 MiB stack between 300 and 500 metrics deep and aborts the process;
/// a 300-deep chain answers but takes ~0.8 s.
/// Claim: the deadline and the limits bound a question's work. A published chain of derived
/// metrics 1 000 deep is planned, compared and prepared recursively before the deadline is first
/// checked. Run on a 2 MiB thread (the `std::thread::spawn` default; the HTTP server serves each
/// connection on such a thread, `http.rs`): it must
/// end in an answer or a typed refusal, within the 1 s deadline plus slack, and never overflow
/// the stack (an overflow aborts this binary).
#[test]
fn rt_a_deep_derived_chain_is_bounded_and_never_overflows_the_stack() {
    let n = 1_000;
    // At 06367e7f the chain validated, so publication would have accepted it. Fixed: validation
    // refuses a metric nested past the bound (ONT-GRAPH-003), and the planner refuses a stored one
    // before recursing (below).
    let refused = chain(n)
        .diagnostics()
        .iter()
        .any(|d| d.section() == "metrics" && d.to_string().contains("ONT-GRAPH-003"));
    assert!(refused, "validation accepts a chain {n} metrics deep");
    let h = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || ask_chain(n))
        .unwrap();
    let (plan_ms, query_ms, r) = h.join().unwrap();
    eprintln!("chain({n}): plan {plan_ms} ms, query {query_ms} ms -> {r:?}");
    assert!(
        query_ms < 5_000,
        "a 1 s deadline let the query run {query_ms} ms"
    );
    assert_eq!(r, Err("unanswerable".to_string()), "a typed refusal");
}
