//! PR 11 C2: the metric planner. A question names a metric, dimensions to group by, filters
//! and a time window; the plan says which grain rows to read, which N:1 joins to follow and
//! which properties each class gives. A fan-out (1:N) path, several routes to one class, an
//! undeclared or contradicted relationship, an unmapped class, a draft metric and a dimension
//! the metric does not declare are refused with their answerability category, never guessed.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_plan::{
    hidden, plan, Category, FilterOp, GroupKey, Join, MetricPlan, PlanBody, PlanError, Question,
    QuestionFilter, TimeWindow,
};
use aikoql_kernel::{
    Aggregation, Cardinality, DefinitionStatus, MetricExpr, OntologyDef, RelDef, SemanticRef,
};
use ontology_shop::{agg, class, dimension, link, mapping, metric, prop, reference, shop_b, timed};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn ask(metric: &str, group_by: &[&str]) -> Question {
    Question {
        metric: metric.into(),
        group_by: group_by.iter().map(|g| g.to_string()).collect(),
        ..Default::default()
    }
}

fn base(p: &MetricPlan) -> &aikoql_kernel::knowledge::metric_plan::BasePlan {
    match &p.body {
        PlanBody::Base(b) => b,
        PlanBody::Derived(_) => panic!("derived: {p:?}"),
    }
}

fn refused(r: Result<MetricPlan, PlanError>) -> Vec<(Category, String)> {
    match r {
        Err(PlanError::Unanswerable(f)) => f.into_iter().map(|f| (f.category, f.message)).collect(),
        other => panic!("not refused: {other:?}"),
    }
}

fn categories(r: Result<MetricPlan, PlanError>) -> BTreeSet<Category> {
    refused(r).into_iter().map(|(c, _)| c).collect()
}

fn join(from: &str, rel: &str, to: &str) -> Join {
    Join {
        from: from.into(),
        relationship: rel.into(),
        to: to.into(),
    }
}

// ---- answerable ------------------------------------------------------------------------------

#[test]
fn revenue_by_region_joins_order_to_customer() {
    let p = plan(&shop_b(), &ask("revenue", &["region"])).unwrap();
    assert_eq!(p.metric, "revenue");
    assert_eq!(p.digest.len(), 64);
    assert_eq!(
        p.group_by,
        vec![GroupKey {
            dimension: "region".into(),
            class: "Customer".into(),
            property: "region".into(),
        }]
    );
    let b = base(&p);
    assert_eq!(b.grain, "Order");
    assert_eq!(b.joins, vec![join("Order", "placed_by", "Customer")]);
    assert_eq!(b.containers["Order"], vec!["shop:order".to_string()]);
    assert_eq!(b.containers["Customer"], vec!["shop:customer".to_string()]);
    assert_eq!(
        b.reads["Order"],
        BTreeSet::from(["amount".to_string(), "placed_at".to_string()])
    );
    assert_eq!(b.reads["Customer"], BTreeSet::from(["region".to_string()]));
}

#[test]
fn an_ungrouped_question_reads_only_the_grain() {
    let p = plan(&shop_b(), &ask("revenue", &[])).unwrap();
    let b = base(&p);
    assert!(b.joins.is_empty(), "{:?}", b.joins);
    assert_eq!(b.reads.keys().collect::<Vec<_>>(), vec!["Order"]);
}

#[test]
fn every_class_the_metric_touches_is_joined_not_only_the_dimensions() {
    // line revenue by sku needs no dimension join, yet reads Order.status and Order.placed_at
    let p = plan(&shop_b(), &ask("line_revenue", &["sku"])).unwrap();
    let b = base(&p);
    assert_eq!(b.grain, "OrderLine");
    assert_eq!(b.joins, vec![join("OrderLine", "line_of", "Order")]);
    assert_eq!(
        b.reads["Order"],
        BTreeSet::from(["placed_at".to_string(), "status".to_string()])
    );
    // two hops, in the order to follow them
    let p = plan(&shop_b(), &ask("line_revenue", &["region"])).unwrap();
    assert_eq!(
        base(&p).joins,
        vec![
            join("OrderLine", "line_of", "Order"),
            join("Order", "placed_by", "Customer"),
        ]
    );
}

#[test]
fn question_filters_and_the_time_window_are_planned() {
    let mut q = ask("revenue", &["region"]);
    q.filters = vec![QuestionFilter {
        dimension: "segment".into(),
        op: FilterOp::Eq,
        value: Literal::Text("smb".into()),
    }];
    q.time = Some(TimeWindow {
        from: Some("2026-02-01".into()),
        to: Some("2026-03-01".into()),
        grain: Some("month".into()),
    });
    // a filter dimension need not be a group dimension, but the metric must declare it
    let mut d = shop_b();
    d.metrics[0].dimensions.push("segment".into());
    let p = plan(&d, &q).unwrap();
    assert_eq!(p.filters.len(), 1);
    assert_eq!(
        (p.filters[0].class.as_str(), p.filters[0].property.as_str()),
        ("Customer", "segment")
    );
    assert_eq!(p.time, q.time);
    assert_eq!(
        base(&p).reads["Customer"],
        BTreeSet::from(["region".to_string(), "segment".to_string()])
    );
}

#[test]
fn an_alias_names_the_metric() {
    let mut d = shop_b();
    d.metrics[0].aliases = vec![aikoql_kernel::TermAlias {
        text: "sales".into(),
        locale: None,
        preferred: false,
        source: None,
    }];
    assert_eq!(plan(&d, &ask("sales", &[])).unwrap().metric, "revenue");
}

#[test]
fn a_derived_metric_plans_each_part_against_the_same_question() {
    let mut d = shop_b();
    d.metrics
        .iter_mut()
        .find(|m| m.id == "aov")
        .unwrap()
        .on_empty = Some(aikoql_kernel::OnEmpty::Zero);
    let p = plan(&d, &ask("aov", &["region"])).unwrap();
    let PlanBody::Derived(parts) = &p.body else {
        panic!("not derived: {p:?}")
    };
    let ids: Vec<&str> = parts.iter().map(|x| x.metric.as_str()).collect();
    assert_eq!(ids, vec!["order_count", "revenue"]);
    for part in parts {
        assert_eq!(part.group_by, p.group_by);
        assert_eq!(
            base(part).joins,
            vec![join("Order", "placed_by", "Customer")]
        );
    }
}

// ---- refused ----------------------------------------------------------------------------------

#[test]
fn a_path_that_fans_out_is_refused_and_says_so() {
    // revenue declares sku, but each order has many lines: summing per sku double-counts
    let r = refused(plan(&shop_b(), &ask("revenue", &["sku"])));
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].0, Category::RelationshipMissing);
    assert!(r[0].1.contains("fans out"), "{}", r[0].1);
    // line revenue by sku is fine: the sku is on the grain
    assert!(plan(&shop_b(), &ask("line_revenue", &["sku"])).is_ok());
}

#[test]
fn unknown_names_are_concept_absent() {
    assert_eq!(
        categories(plan(&shop_b(), &ask("profit", &[]))),
        BTreeSet::from([Category::ConceptAbsent])
    );
    assert_eq!(
        categories(plan(&shop_b(), &ask("revenue", &["planet"]))),
        BTreeSet::from([Category::ConceptAbsent])
    );
}

#[test]
fn a_dimension_the_metric_does_not_declare_is_metric_undefined() {
    let r = refused(plan(&shop_b(), &ask("revenue", &["segment"])));
    assert_eq!(r[0].0, Category::MetricUndefined, "{r:?}");
    assert!(r[0].1.contains("segment"), "{}", r[0].1);
}

#[test]
fn only_published_or_certified_metrics_run() {
    for (status, runs) in [
        (DefinitionStatus::Published, true),
        (DefinitionStatus::Certified, true),
        (DefinitionStatus::Draft, false),
        (DefinitionStatus::Approved, false),
        (DefinitionStatus::ReviewRequired, false),
        (DefinitionStatus::Deprecated, false),
        (DefinitionStatus::Discovered, false),
    ] {
        let mut d = shop_b();
        d.metrics[0].status = status;
        let r = plan(&d, &ask("revenue", &[]));
        if runs {
            assert!(r.is_ok(), "{status:?}: {r:?}");
        } else {
            let r = refused(r);
            assert_eq!(r[0].0, Category::MetricUndefined, "{status:?}");
        }
    }
}

#[test]
fn a_metric_that_fails_its_checks_is_metric_undefined() {
    let mut d = shop_b();
    d.metrics[0].expression = agg(AggFunc::Sum, prop("Customer", "region"));
    assert!(categories(plan(&d, &ask("revenue", &[]))).contains(&Category::MetricUndefined));
}

#[test]
fn several_routes_to_one_class_are_ambiguous_never_the_shortest() {
    let mut d = shop_b();
    // a line also names its customer directly: OrderLine to Customer two ways
    d.insert_relationship(reference("ship_to", "OrderLine", "Customer"));
    d.mappings[2]
        .links
        .push(link("ship_to", "customer_id", "shop:customer"));
    let r = refused(plan(&d, &ask("line_revenue", &["region"])));
    assert_eq!(r[0].0, Category::Ambiguous, "{r:?}");
    assert!(
        r[0].1.contains("ship_to") && r[0].1.contains("line_of"),
        "{}",
        r[0].1
    );
}

#[test]
fn a_link_without_a_declared_relationship_is_not_a_join() {
    let mut d = shop_b();
    d.relationships.clear();
    d.insert_relationship(reference("line_of", "OrderLine", "Order"));
    let r = refused(plan(&d, &ask("revenue", &["region"])));
    assert_eq!(r[0].0, Category::RelationshipMissing, "{r:?}");
    // declared between other classes is not declared for this link either
    let mut d = shop_b();
    d.relationships.clear();
    d.insert_relationship(reference("placed_by", "OrderLine", "Customer"));
    d.insert_relationship(reference("line_of", "OrderLine", "Order"));
    assert_eq!(
        categories(plan(&d, &ask("revenue", &["region"]))),
        BTreeSet::from([Category::RelationshipMissing])
    );
}

#[test]
fn a_declared_cardinality_that_allows_many_targets_contradicts_the_link() {
    for c in [Cardinality::OneToMany, Cardinality::ManyToMany] {
        let mut d = shop_b();
        d.insert_relationship(RelDef {
            cardinality: Some(c.clone()),
            ..reference("placed_by", "Order", "Customer")
        });
        let r = refused(plan(&d, &ask("revenue", &["region"])));
        assert_eq!(r[0].0, Category::RelationshipMissing, "{c:?}");
        assert!(r[0].1.contains("fans out"), "{c:?}: {}", r[0].1);
    }
    // 1:1 and an undeclared cardinality never fan out
    for c in [Some(Cardinality::OneToOne), None] {
        let mut d = shop_b();
        d.insert_relationship(RelDef {
            cardinality: c.clone(),
            ..reference("placed_by", "Order", "Customer")
        });
        assert!(plan(&d, &ask("revenue", &["region"])).is_ok(), "{c:?}");
    }
}

#[test]
fn an_unmapped_class_is_unmapped() {
    let mut d = shop_b();
    d.mappings.retain(|m| m.class != "Customer");
    assert!(categories(plan(&d, &ask("revenue", &["region"]))).contains(&Category::Unmapped));
    let mut d = shop_b();
    d.mappings.retain(|m| m.class != "Order");
    assert!(categories(plan(&d, &ask("revenue", &[]))).contains(&Category::Unmapped));
}

#[test]
fn a_link_to_a_container_no_mapping_maps_is_not_a_join() {
    let mut d = shop_b();
    d.mappings[1].links = vec![link("placed_by", "customer_id", "shop:client")];
    assert_eq!(
        categories(plan(&d, &ask("revenue", &["region"]))),
        BTreeSet::from([Category::RelationshipMissing])
    );
}

#[test]
fn a_grain_in_several_containers_with_different_links_is_ambiguous() {
    let mut d = shop_b();
    // a second order container whose rows name their customer by another relationship
    d.insert_relationship(reference("billed_to", "Order", "Customer"));
    d.mappings.push(mapping(
        "Order",
        "shop:order_archive",
        vec![link("billed_to", "customer_id", "shop:customer")],
    ));
    let r = refused(plan(&d, &ask("revenue", &["region"])));
    assert_eq!(r[0].0, Category::Ambiguous, "{r:?}");
    assert!(r[0].1.contains("shop:order_archive"), "{}", r[0].1);
    // the same links in both containers are one plan over both
    let mut d = shop_b();
    d.mappings.push(mapping(
        "Order",
        "shop:order_archive",
        vec![link("placed_by", "customer_id", "shop:customer")],
    ));
    let p = plan(&d, &ask("revenue", &["region"])).unwrap();
    assert_eq!(
        base(&p).containers["Order"],
        vec!["shop:order".to_string(), "shop:order_archive".to_string()]
    );
}

#[test]
fn a_time_grain_needs_the_metric_s_time() {
    let mut d = shop_b();
    d.metrics[0].time = None;
    let mut q = ask("revenue", &[]);
    q.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    assert!(categories(plan(&d, &q)).contains(&Category::TimeRangeUnsupported));
}

#[test]
fn a_derived_part_must_declare_every_group_dimension() {
    let mut d = shop_b();
    let aov = d.metrics.iter_mut().find(|m| m.id == "aov").unwrap();
    aov.dimensions = vec!["region".into(), "segment".into()];
    aov.on_empty = Some(aikoql_kernel::OnEmpty::Zero);
    let r = refused(plan(&d, &ask("aov", &["segment"])));
    assert_eq!(r[0].0, Category::MetricUndefined, "{r:?}");
    assert!(
        r[0].1.contains("revenue") || r[0].1.contains("order_count"),
        "{}",
        r[0].1
    );
}

#[test]
fn a_lattice_with_too_many_routes_is_ambiguous_and_quick() {
    // seven diamonds in a row: 2^7 = 128 routes from the grain to the last class
    let mut d = shop_b();
    let mut prev = "Order".to_string();
    for i in 0..7 {
        let (a, b, next) = (format!("A{i}"), format!("B{i}"), format!("J{i}"));
        for c in [&a, &b, &next] {
            class(&mut d, c, &[]);
            d.mappings.push(mapping(c, &format!("shop:{c}"), vec![]));
        }
        for (from, to) in [(&prev, &a), (&prev, &b), (&a, &next), (&b, &next)] {
            let name = format!("{from}_{to}");
            d.insert_relationship(reference(&name, from, to));
            let m = d.mappings.iter_mut().find(|m| &m.class == from).unwrap();
            m.links.push(link(&name, "k", &format!("shop:{to}")));
        }
        prev = next;
    }
    class(&mut d, &prev, &[("depth", "Text")]);
    d.dimensions.push(dimension("deep", &prev, "depth"));
    d.metrics[0].dimensions.push("deep".into());
    let started = std::time::Instant::now();
    assert_eq!(
        categories(plan(&d, &ask("revenue", &["deep"]))),
        BTreeSet::from([Category::Ambiguous])
    );
    assert!(started.elapsed().as_secs() < 5);
}

#[test]
fn a_malformed_question_is_invalid_not_unanswerable() {
    let mut q = ask("revenue", &["region", "region"]);
    assert!(matches!(plan(&shop_b(), &q), Err(PlanError::Invalid(_))));
    q.group_by = vec!["region".into()];
    q.time = Some(TimeWindow {
        grain: Some("fortnight".into()),
        ..Default::default()
    });
    assert!(matches!(plan(&shop_b(), &q), Err(PlanError::Invalid(_))));
    q.time = Some(TimeWindow {
        from: Some("2026-13-01".into()),
        ..Default::default()
    });
    assert!(matches!(plan(&shop_b(), &q), Err(PlanError::Invalid(_))));
    q.time = Some(TimeWindow {
        from: Some("2026-03-01".into()),
        to: Some("2026-02-01".into()),
        grain: None,
    });
    assert!(matches!(plan(&shop_b(), &q), Err(PlanError::Invalid(_))));
}

#[test]
fn refusals_never_echo_more_than_the_question_named() {
    let hostile = "<script>x</script>";
    for q in [ask(hostile, &[]), ask("revenue", &[hostile])] {
        for (_, m) in refused(plan(&shop_b(), &q)) {
            assert!(!m.contains("<script>"), "{m}");
        }
    }
}

// ---- C3: stored columns, rate tables and authorization before any read ----------------------

/// shop_b with an FxRate table and revenue_usd converting EUR orders to USD.
fn shop_fx() -> OntologyDef {
    let mut d = shop_b();
    class(
        &mut d,
        "FxRate",
        &[
            ("from_currency", "Text"),
            ("to_currency", "Text"),
            ("rate", "Float"),
        ],
    );
    d.mappings.push(mapping("FxRate", "shop:fxrate", vec![]));
    let mut m = metric(
        "revenue_usd",
        agg(
            AggFunc::Sum,
            MetricExpr::Call {
                function: "convert_currency".into(),
                args: vec![
                    prop("Order", "amount"),
                    ontology_shop::lit(Literal::Text("USD".into())),
                    ontology_shop::lit(Literal::Text("FxRate".into())),
                ],
            },
        ),
        Aggregation::Additive,
    );
    m.status = DefinitionStatus::Published;
    m.time = timed("Order", "placed_at");
    d.metrics.push(m);
    d
}

#[test]
fn the_plan_names_each_stored_column_as_the_mapping_renames_it() {
    let mut d = shop_b();
    // two stored columns map to amount: the first in column order is read
    d.mappings[1].property_map = BTreeMap::from([
        ("amt_b".into(), "amount".into()),
        ("amt_a".into(), "amount".into()),
    ]);
    let p = plan(&d, &ask("revenue", &["region"])).unwrap();
    let cols = &base(&p).columns;
    assert_eq!(cols["shop:order"]["amount"], "amt_a");
    // a property the mapping does not rename is stored under its own name
    assert_eq!(cols["shop:order"]["placed_at"], "placed_at");
    assert_eq!(cols["shop:customer"]["region"], "region");
}

#[test]
fn rate_tables_are_part_of_the_plan() {
    let p = plan(&shop_fx(), &ask("revenue_usd", &["region"])).unwrap();
    let b = base(&p);
    assert_eq!(
        b.rates["FxRate"],
        BTreeSet::from(["from_currency".into(), "rate".into(), "to_currency".into()])
    );
    assert_eq!(b.containers["FxRate"], vec!["shop:fxrate".to_string()]);
    assert_eq!(b.columns["shop:fxrate"]["rate"], "rate");
    let mut d = shop_fx();
    d.mappings.retain(|m| m.class != "FxRate");
    assert!(categories(plan(&d, &ask("revenue_usd", &[]))).contains(&Category::Unmapped));
}

#[test]
fn a_hidden_column_refuses_the_question_naming_the_class_not_the_column() {
    let p = plan(&shop_fx(), &ask("revenue_usd", &["region"])).unwrap();
    assert!(hidden(&p, |_, _| false).is_empty());
    // a hidden column the plan never reads changes nothing
    assert!(hidden(&p, |c, col| c == "shop:customer" && col == "segment").is_empty());
    for (container, column, class) in [
        ("shop:customer", "region", "Customer"),
        ("shop:order", "amount", "Order"),
        ("shop:order", "placed_at", "Order"),
        ("shop:fxrate", "rate", "FxRate"),
    ] {
        let f = hidden(&p, |c, col| c == container && col == column);
        assert_eq!(f.len(), 1, "{container}.{column}: {f:?}");
        assert_eq!(f[0].category, Category::SourceInaccessible);
        assert!(f[0].message.contains(class), "{}", f[0].message);
        assert!(!f[0].message.contains(column), "{}", f[0].message);
    }
    // the mask names stored columns: a renamed column is hidden by its stored name
    let mut d = shop_fx();
    d.mappings[1].property_map = BTreeMap::from([("amt".into(), "amount".into())]);
    let p = plan(&d, &ask("revenue_usd", &[])).unwrap();
    assert_eq!(
        hidden(&p, |c, col| c == "shop:order" && col == "amt").len(),
        1
    );
    assert!(hidden(&p, |c, col| c == "shop:order" && col == "amount").is_empty());
}

#[test]
fn a_hidden_link_column_refuses_a_question_that_joins_on_it() {
    // revenue by region joins Order to Customer on customer_id at both ends
    let p = plan(&shop_b(), &ask("revenue", &["region"])).unwrap();
    assert_eq!(
        base(&p).link_columns["shop:order"],
        BTreeSet::from(["customer_id".to_string()])
    );
    for container in ["shop:order", "shop:customer"] {
        let f = hidden(&p, |c, col| c == container && col == "customer_id");
        assert_eq!(f.len(), 1, "{container}: {f:?}");
        assert_eq!(f[0].category, Category::SourceInaccessible);
        assert!(!f[0].message.contains("customer_id"), "{}", f[0].message);
    }
    // an ungrouped question joins nothing, so the hidden key changes nothing
    let p = plan(&shop_b(), &ask("revenue", &[])).unwrap();
    assert!(hidden(&p, |_, col| col == "customer_id").is_empty());
}

#[test]
fn a_derived_metric_is_refused_when_any_part_reads_a_hidden_column() {
    let mut d = shop_b();
    d.metrics
        .iter_mut()
        .find(|m| m.id == "aov")
        .unwrap()
        .on_empty = Some(aikoql_kernel::OnEmpty::Zero);
    let p = plan(&d, &ask("aov", &["region"])).unwrap();
    assert_eq!(
        hidden(&p, |c, col| c == "shop:order" && col == "amount").len(),
        1
    );
}

// ---- determinism -----------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, rng_seed: proptest::test_runner::RngSeed::Fixed(20261212), ..ProptestConfig::default() })]
    /// The same ontology in any section order gives the same plan.
    #[test]
    fn section_order_never_changes_the_plan(seed in any::<u64>()) {
        let d = shop_b();
        let mut s = d.clone();
        let mut x = seed | 1;
        let mut next = move |n: usize| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x % n as u64) as usize };
        for i in (1..s.metrics.len()).rev() { let j = next(i + 1); s.metrics.swap(i, j); }
        for i in (1..s.dimensions.len()).rev() { let j = next(i + 1); s.dimensions.swap(i, j); }
        for i in (1..s.mappings.len()).rev() { let j = next(i + 1); s.mappings.swap(i, j); }
        for q in [ask("revenue", &["region"]), ask("line_revenue", &["region", "sku"]), ask("aov", &["region"])] {
            prop_assert_eq!(plan(&d, &q), plan(&s, &q));
        }
    }
}

// ---- seeded fuzz: random class graphs against a brute-force route oracle ----------------------

/// An edge of a random graph: a link from class `from` to class `to`; `declared` says whether
/// its relationship exists, `fans` whether that relationship's cardinality allows many targets.
#[derive(Clone, Debug)]
struct E {
    from: usize,
    to: usize,
    declared: bool,
    fans: bool,
}

fn graph_def(n: usize, edges: &[E], dims: &[usize]) -> OntologyDef {
    let mut d = OntologyDef {
        namespace: "fuzz".into(),
        version: "1".into(),
        ..Default::default()
    };
    for c in 0..n {
        class(&mut d, &format!("C{c}"), &[(&format!("p{c}"), "Text")]);
        d.mappings
            .push(mapping(&format!("C{c}"), &format!("s:c{c}"), vec![]));
    }
    for (i, e) in edges.iter().enumerate() {
        let rel = format!("r{i}");
        d.mappings[e.from]
            .links
            .push(link(&rel, "k", &format!("s:c{}", e.to)));
        if e.declared {
            let fans = if e.fans {
                Cardinality::OneToMany
            } else {
                Cardinality::ManyToOne
            };
            d.insert_relationship(RelDef {
                cardinality: Some(fans),
                ..reference(&rel, &format!("C{}", e.from), &format!("C{}", e.to))
            });
        }
    }
    for c in dims {
        d.dimensions.push(dimension(
            &format!("d{c}"),
            &format!("C{c}"),
            &format!("p{c}"),
        ));
    }
    let mut m = metric(
        "m",
        agg(AggFunc::Count, prop("C0", "p0")),
        Aggregation::Additive,
    );
    m.grain = vec![SemanticRef::Class("C0".into())];
    m.dimensions = dims.iter().map(|c| format!("d{c}")).collect();
    m.status = DefinitionStatus::Published;
    d.metrics.push(m);
    d
}

/// Every simple route of declared links from class 0 to `t`: (edge indexes, any fan-out edge).
fn routes(edges: &[E], t: usize) -> Vec<(Vec<usize>, bool)> {
    fn go(
        at: usize,
        t: usize,
        edges: &[E],
        seen: &mut Vec<usize>,
        path: &mut Vec<usize>,
        fan: bool,
        out: &mut Vec<(Vec<usize>, bool)>,
    ) {
        if at == t {
            out.push((path.clone(), fan));
            return;
        }
        for (i, e) in edges.iter().enumerate() {
            if e.from == at && e.declared && !seen.contains(&e.to) {
                seen.push(e.to);
                path.push(i);
                go(e.to, t, edges, seen, path, fan || e.fans, out);
                path.pop();
                seen.pop();
            }
        }
    }
    let mut out = Vec::new();
    go(0, t, edges, &mut vec![0], &mut Vec::new(), false, &mut out);
    out
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, rng_seed: proptest::test_runner::RngSeed::Fixed(20261214), ..ProptestConfig::default() })]
    #[test]
    fn plans_agree_with_a_brute_force_route_oracle(
        n in 2usize..6,
        raw in proptest::collection::vec((0usize..6, 0usize..6, proptest::bool::weighted(0.85), proptest::bool::weighted(0.15)), 0..9),
        picks in proptest::collection::vec(0usize..6, 0..3),
    ) {
        let edges: Vec<E> = raw.into_iter()
            .map(|(f, t, declared, fans)| E { from: f % n, to: t % n, declared, fans })
            .filter(|e| e.from != e.to)
            .collect();
        let mut dims: Vec<usize> = picks.into_iter().map(|c| c % n).collect();
        dims.sort_unstable();
        dims.dedup();
        let d = graph_def(n, &edges, &dims);
        let names: Vec<String> = dims.iter().map(|c| format!("d{c}")).collect();
        let q = ask("m", &names.iter().map(String::as_str).collect::<Vec<_>>());
        let got = plan(&d, &q);
        // the oracle: each asked class needs exactly one route without a fan-out edge, and the
        // routes must agree on how each class is reached
        let mut want: BTreeSet<Category> = BTreeSet::new();
        let mut via: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
        for &t in dims.iter().filter(|&&t| t != 0) {
            let all = routes(&edges, t);
            let clean: Vec<&Vec<usize>> = all.iter().filter(|(_, f)| !f).map(|(p, _)| p).collect();
            match clean.as_slice() {
                [] => { want.insert(Category::RelationshipMissing); }
                [one] => {
                    for &i in one.iter() {
                        if *via.entry(edges[i].to).or_insert(i) != i {
                            want.insert(Category::Ambiguous);
                        }
                    }
                }
                _ => { want.insert(Category::Ambiguous); }
            }
        }
        match got {
            Ok(p) => {
                prop_assert!(want.is_empty(), "planned, yet the oracle refuses {:?}", want);
                let b = base(&p);
                // joins form a tree from the grain, each class once, in an order to follow
                let mut have = BTreeSet::from(["C0".to_string()]);
                for j in &b.joins {
                    prop_assert!(have.contains(&j.from), "{:?} before its source", j);
                    prop_assert!(have.insert(j.to.clone()), "{} reached twice", j.to);
                }
                for c in b.reads.keys() {
                    prop_assert!(have.contains(c), "{} read but not joined", c);
                    prop_assert!(b.containers.contains_key(c));
                }
                // every column the plan reads refuses when hidden; a column it never reads does not
                prop_assert!(hidden(&p, |_, col| col == "never_read").is_empty());
                // a join's key column refuses when hidden, at either end
                for (container, cols) in &b.link_columns {
                    for col in cols {
                        let f = hidden(&p, |c, x| c == container && x == col);
                        prop_assert_eq!(f.len(), 1, "link {}.{} hidden, yet {:?}", container, col, f);
                    }
                }
                prop_assert_eq!(b.joins.is_empty(), b.link_columns.is_empty());
                for j in &b.joins {
                    prop_assert!(b.containers.contains_key(&j.to), "{} joined, no containers", j.to);
                }
                for (container, cols) in &b.columns {
                    for col in cols.values() {
                        let f = hidden(&p, |c, x| c == container && x == col);
                        prop_assert_eq!(f.len(), 1, "{}.{} hidden, yet {:?}", container, col, f);
                    }
                }
            }
            Err(PlanError::Unanswerable(f)) => {
                let cats: BTreeSet<Category> = f.iter().map(|f| f.category).collect();
                // the planner may stop at the first conflict, so it reports a subset
                prop_assert!(!want.is_empty(), "refused {:?}, yet the oracle plans", f);
                prop_assert!(cats.is_subset(&want), "planner {:?}, oracle {:?}", cats, want);
            }
            Err(e) => prop_assert!(false, "a valid question is never invalid: {:?}", e),
        }
    }
}

#[test]
fn the_shared_fixture_is_unchanged() {
    // the planner tests build on ontology_shop: its metrics keep their ids and grain
    let ids: Vec<String> = shop_b().metrics.iter().map(|m| m.id.clone()).collect();
    assert_eq!(ids, vec!["revenue", "order_count", "aov", "line_revenue"]);
}

#[test]
fn parts_timed_differently_cannot_answer_a_question_about_time() {
    let mut d = shop_b();
    // order_count's days start five and a half hours before revenue's
    d.metrics
        .iter_mut()
        .find(|m| m.id == "order_count")
        .unwrap()
        .time
        .as_mut()
        .unwrap()
        .timezone = "+05:30".into();
    let mut q = ask("aov", &[]);
    q.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    let r = refused(plan(&d, &q));
    assert!(
        r.iter().any(|(c, m)| *c == Category::MetricUndefined
            && m.contains("aov")
            && m.contains("timed differently")),
        "{r:?}"
    );
    // a window alone is a question about time too
    q.time = Some(TimeWindow {
        from: Some("2026-02-01".into()),
        ..Default::default()
    });
    assert!(plan(&d, &q).is_err());
    // with no time in the question, how the parts are timed does not matter
    assert!(plan(&d, &ask("aov", &[])).is_ok());
}

// ---- C6 answerability: every category that applies ---------------------------------------------

fn semi_additive_revenue() -> OntologyDef {
    let mut d = shop_b();
    d.metrics[0].aggregation = Some(Aggregation::SemiAdditive {
        non_additive_over: vec!["time".into()],
        period_value: aikoql_kernel::PeriodValue::LastInPeriod,
        entity: SemanticRef::Property {
            class: "Order".into(),
            property: "status".into(),
        },
    });
    d
}

#[test]
fn a_semi_additive_metric_needs_a_time_grain() {
    let d = semi_additive_revenue();
    assert_eq!(
        categories(plan(&d, &ask("revenue", &[]))),
        BTreeSet::from([Category::TimeRangeUnsupported])
    );
    let mut windowed = ask("revenue", &[]);
    windowed.time = Some(TimeWindow {
        from: Some("2026-01-01".into()),
        to: Some("2026-02-01".into()),
        grain: None,
    });
    assert_eq!(
        categories(plan(&d, &windowed)),
        BTreeSet::from([Category::TimeRangeUnsupported]),
        "a window without a grain still sums across time"
    );
    let mut monthly = ask("revenue", &[]);
    monthly.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    assert!(plan(&d, &monthly).is_ok(), "{:?}", plan(&d, &monthly));
}

#[test]
fn a_metric_that_does_not_resolve_still_reports_the_dimensions_it_cannot_find() {
    let mut d = shop_b();
    let sales = aikoql_kernel::TermAlias {
        text: "sales".into(),
        locale: None,
        preferred: false,
        source: None,
    };
    d.metrics[0].aliases = vec![sales.clone()];
    d.metrics[1].aliases = vec![sales];
    assert_eq!(
        categories(plan(&d, &ask("sales", &["planet"]))),
        BTreeSet::from([Category::Ambiguous, Category::ConceptAbsent])
    );
    let r = refused(plan(&d, &ask("profit", &["planet", "moon"])));
    assert_eq!(r.len(), 3, "the metric and both dimensions: {r:?}");
    assert!(
        r.iter().all(|(c, _)| *c == Category::ConceptAbsent),
        "{r:?}"
    );
    let mut filtered = ask("profit", &[]);
    filtered.filters = vec![QuestionFilter {
        dimension: "galaxy".into(),
        op: FilterOp::Eq,
        value: Literal::Text("x".into()),
    }];
    let r = refused(plan(&d, &filtered));
    assert_eq!(r.len(), 2, "the metric and the filter's dimension: {r:?}");
    assert!(r.iter().any(|(_, m)| m.contains("filters[0]")), "{r:?}");
    // a known dimension is not reported against a metric that does not resolve
    let r = refused(plan(&d, &ask("profit", &["region"])));
    assert_eq!(r.len(), 1, "{r:?}");
}

#[test]
fn every_category_that_applies_is_reported_together() {
    let mut d = shop_b();
    d.metrics[0].status = DefinitionStatus::Draft;
    d.metrics[0].time = None;
    let mut q = ask("revenue", &["sku", "planet", "segment"]);
    q.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    assert_eq!(
        categories(plan(&d, &q)),
        BTreeSet::from([
            Category::ConceptAbsent,
            Category::MetricUndefined,
            Category::RelationshipMissing,
            Category::TimeRangeUnsupported,
        ])
    );
}

// ---- C9 adversarial: a question's lists are bounded before any lookup ----

#[test]
fn a_question_with_more_dimensions_or_filters_than_the_cap_is_invalid_before_any_lookup() {
    use aikoql_kernel::knowledge::metric_plan::{MAX_FILTERS, MAX_GROUP_BY};
    let names = |n: usize| (0..n).map(|i| format!("x{i}")).collect::<Vec<_>>();
    let filters = |n: usize| {
        (0..n)
            .map(|i| QuestionFilter {
                dimension: format!("d{i}"),
                op: FilterOp::Eq,
                value: Literal::Text("EU".into()),
            })
            .collect::<Vec<_>>()
    };
    // at the cap: planned as usual (every unknown name is a finding)
    let at = Question {
        metric: "revenue".into(),
        group_by: names(MAX_GROUP_BY),
        filters: filters(MAX_FILTERS),
        ..Default::default()
    };
    let found = refused(plan(&shop_b(), &at));
    assert!(!found.is_empty() && found.len() <= MAX_GROUP_BY + MAX_FILTERS + 1);
    // one past it: refused whole, with one message naming the cap, never a finding per name
    for q in [
        Question {
            group_by: names(MAX_GROUP_BY + 1),
            ..at.clone()
        },
        Question {
            filters: filters(MAX_FILTERS + 1),
            ..at.clone()
        },
        Question {
            metric: "no such metric".into(),
            group_by: names(100_000),
            ..Default::default()
        },
    ] {
        match plan(&shop_b(), &q) {
            Err(PlanError::Invalid(m)) => assert!(m.contains("at most"), "{m}"),
            other => panic!("{other:?}"),
        }
    }
}

/// `base` counts orders; each further metric adds the metric before it and `back` metrics before
/// that (itself, for `back` 0): `back` 0 is a chain, 1 a Fibonacci-shaped graph.
fn derived_graph(n: usize, back: usize) -> OntologyDef {
    let mut d = shop_b();
    let mut m = metric(
        "g0",
        agg(AggFunc::Count, prop("Order", "status")),
        Aggregation::Additive,
    );
    m.status = DefinitionStatus::Published;
    m.time = timed("Order", "placed_at");
    d.metrics.push(m.clone());
    m.id = "g1".into();
    d.metrics.push(m);
    for i in 2..=n {
        let mut m = metric(
            &format!("g{i}"),
            MetricExpr::Arith {
                op: aikoql_kernel::knowledge::metric::ArithOp::Add,
                left: Box::new(MetricExpr::Metric(format!("g{}", i - 1))),
                right: Box::new(MetricExpr::Metric(format!("g{}", i - 1 - back))),
            },
            Aggregation::Derived,
        );
        m.status = DefinitionStatus::Published;
        m.on_empty = Some(aikoql_kernel::OnEmpty::Zero);
        d.metrics.push(m);
    }
    d
}

fn graph_003(d: &OntologyDef, id: &str) -> bool {
    let i = d.metrics.iter().position(|m| m.id == id).unwrap();
    d.diagnostics()
        .iter()
        .any(|x| x.element() == Some(i) && x.to_string().contains("ONT-GRAPH-003"))
}

/// Red team F3/F4: a derived metric nests at most 64 metrics and expands to at most 256 plan
/// nodes. Validation refuses past either (ONT-GRAPH-003) and the planner refuses a stored one
/// before planning any part, so its recursion is bounded; at the bound it plans, on a 2 MiB
/// thread (the HTTP server's connection threads).
#[test]
fn a_derived_metric_is_bounded_in_depth_and_in_plan_nodes() {
    let nodes = |p: &MetricPlan| {
        let (mut n, mut todo) = (0, vec![p]);
        while let Some(p) = todo.pop() {
            n += 1;
            if let PlanBody::Derived(parts) = &p.body {
                todo.extend(parts);
            }
        }
        n
    };
    // a chain: g1 counts orders (depth 1) and each g{i} adds g{i-1} to itself, so g{i} is i deep
    let chain = derived_graph(70, 0);
    let deepest_ok = "g64";
    assert!(!graph_003(&chain, deepest_ok));
    assert!(graph_003(&chain, "g65"));
    let h = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let ok = plan(&chain, &ask(deepest_ok, &[])).map(|p| nodes(&p));
            let over = plan(&chain, &ask("g65", &[]));
            (ok, over)
        })
        .unwrap();
    let (ok, over) = h.join().unwrap();
    assert_eq!(ok.unwrap(), 64);
    assert!(
        matches!(&over, Err(PlanError::Unanswerable(f)) if f.iter().all(|f| f.category == Category::MetricUndefined)),
        "{over:?}"
    );
    // Fibonacci-shaped: g10 expands to 177 nodes, g11 to 287
    let fib = derived_graph(12, 1);
    assert!(!graph_003(&fib, "g10"));
    assert!(graph_003(&fib, "g11"));
    assert_eq!(nodes(&plan(&fib, &ask("g10", &[])).unwrap()), 177);
    assert!(plan(&fib, &ask("g11", &[])).is_err());
}
