//! Size budget of metrics stored inline in the ontology object: encoded bytes and the time to
//! decode and validate at 100, 1,000 and 10,000 metrics. The byte count is pinned; the timing is
//! a measurement (`cargo test --release --test ontology_size_budget -- --ignored --nocapture`).

mod ontology_shop;
use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp};
use aikoql_kernel::{Aggregation, MetricExpr, OntologyDef, Value};
use ontology_shop::*;

/// The shop plus `n` metrics: a third summed from rows, the rest derived from earlier ones.
fn with_metrics(n: usize) -> OntologyDef {
    let mut def = shop();
    for i in 0..n {
        let e = if i % 3 == 0 {
            agg(AggFunc::Sum, prop("Order", "amount"))
        } else {
            MetricExpr::Arith {
                op: ArithOp::Add,
                left: Box::new(MetricExpr::Metric(format!("m{}", i - 1))),
                right: Box::new(MetricExpr::Metric("revenue".into())),
            }
        };
        let a = if i % 3 == 0 {
            Aggregation::Additive
        } else {
            Aggregation::Derived
        };
        def.metrics.push(metric(&format!("m{i}"), e, a));
    }
    def
}

fn encoded_bytes(def: &OntologyDef) -> usize {
    fn size(v: &Value) -> usize {
        match v {
            Value::Null | Value::Bool(_) => 1,
            Value::Int(_) | Value::Float(_) => 8,
            Value::Text(s) => s.len(),
            Value::Bytes(b) => b.len(),
            Value::List(xs) => xs.iter().map(size).sum::<usize>() + 1,
            Value::Map(m) => m.iter().map(|(k, v)| k.len() + size(v)).sum::<usize>() + 1,
        }
    }
    def.to_property_map()
        .iter()
        .map(|(k, v)| k.len() + size(v))
        .sum()
}

/// The JSON a REST or MCP save sends, whose body is capped at 1 MiB.
fn json_bytes(def: &OntologyDef) -> usize {
    fn json(v: &Value) -> serde_json::Value {
        match v {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => (*b).into(),
            Value::Int(i) => (*i).into(),
            Value::Float(f) => (*f).into(),
            Value::Text(s) => s.clone().into(),
            Value::Bytes(b) => b.len().into(),
            Value::List(xs) => xs.iter().map(json).collect(),
            Value::Map(m) => m.iter().map(|(k, v)| (k.clone(), json(v))).collect(),
        }
    }
    let map: serde_json::Map<String, serde_json::Value> = def
        .to_property_map()
        .iter()
        .map(|(k, v)| (k.clone(), json(v)))
        .collect();
    serde_json::to_vec(&serde_json::json!({ "definition": map }))
        .unwrap()
        .len()
}

#[test]
fn a_stored_metric_costs_a_bounded_number_of_bytes() {
    // the cost of one metric does not grow with how many there are
    let base = encoded_bytes(&with_metrics(0));
    let per = |n: usize| (encoded_bytes(&with_metrics(n)) - base) / n;
    let (small, large) = (per(100), per(10_000));
    assert!(small <= 400, "{small} bytes per metric");
    assert!(
        large <= small + 16,
        "{large} bytes per metric at 10k vs {small} at 100"
    );
}

#[test]
#[ignore = "measurement: run in release with --nocapture"]
fn size_budget() {
    for n in [100, 1_000, 10_000] {
        let props = with_metrics(n).to_property_map();
        let bytes = encoded_bytes(&with_metrics(n));
        let json = json_bytes(&with_metrics(n));
        let mut samples = Vec::new();
        for _ in 0..5 {
            let t = std::time::Instant::now();
            let def = OntologyDef::from_property_map(&props).expect("valid");
            samples.push(t.elapsed().as_secs_f64() * 1e3);
            assert_eq!(def.metrics.len(), 3 + n);
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "{{\"metrics\": {n}, \"encoded_bytes\": {bytes}, \"save_json_bytes\": {json}, \"decode_validate_ms_median\": {:.2}, \"min\": {:.2}, \"max\": {:.2}}}",
            samples[2], samples[0], samples[4]
        );
    }
}
