//! PR 11 C5a: a metric plan run against a real kernel. Rows come from one pinned snapshot, joins
//! follow stored edges (a row with no edge keeps its fact under a null dimension; a row with two
//! edges for one join is an error, never a double count), rows are the caller's in its tenant, a
//! hidden column refuses before any read, and a group no aggregate counts a row in is not listed.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_plan::Finding;
use aikoql_kernel::knowledge::metric_plan::{
    plan, Category, FilterOp, PlanError, QuestionFilter, TimeWindow,
};
use aikoql_kernel::knowledge::metric_plan::{MetricPlan, Question};
use aikoql_kernel::metric_exec::{
    answerable, query, run, Answer, Context, ExecError, IndexBudget, Limits, Provenance,
};
use aikoql_kernel::*;
use ontology_shop::{agg, class, dimension, mapping, metric, prop, shop_b};
use std::sync::Arc;

fn mk() -> Kernel {
    let clock = Arc::new(ManualClock::new(10_000));
    Kernel::open(Arc::new(MemoryEngine::new()), clock, 0xC0FFEE).unwrap()
}

fn alice() -> Subject {
    Subject::new("alice")
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn put(
    k: &Kernel,
    ty: &str,
    tenant: Option<&str>,
    props: &[(&str, Value)],
    edges: &[(&str, KOID)],
) -> KOID {
    let mut req = RememberRequest::create(
        alice(),
        Metadata {
            type_name: ty.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in props {
        req.properties.insert((*key).into(), v.clone());
    }
    for (rel, target) in edges {
        req.relationships.push(RelationshipRef {
            rel_type: (*rel).into(),
            target: *target,
            direction: Direction::Outbound,
        });
    }
    k.remember(req).unwrap().koid
}

/// Two customers, four orders (one cancelled, one with no customer edge), four lines (one on
/// the cancelled order, the only SKU-C line).
fn shop_data(k: &Kernel, tenant: Option<&str>) {
    let c1 = put(
        k,
        "shop:customer",
        tenant,
        &[("region", text("EU")), ("segment", text("smb"))],
        &[],
    );
    let c2 = put(
        k,
        "shop:customer",
        tenant,
        &[("region", text("IN")), ("segment", text("ent"))],
        &[],
    );
    let order = |amount: &str, status: &str, at: &str, by: Option<KOID>| {
        let edges: Vec<(&str, KOID)> = by.map(|c| ("placed_by", c)).into_iter().collect();
        put(
            k,
            "shop:order",
            tenant,
            &[
                ("amount", text(amount)),
                ("status", text(status)),
                ("placed_at", text(at)),
            ],
            &edges,
        )
    };
    let o1 = order("100.00", "paid", "2026-01-10T12:00:00Z", Some(c1));
    let o2 = order("50.00", "cancelled", "2026-01-20T12:00:00Z", Some(c1));
    let o3 = order("30.00", "paid", "2026-02-03T12:00:00Z", Some(c2));
    order("20.00", "paid", "2026-02-05T12:00:00Z", None);
    for (sku, amount, o) in [
        ("A", "60.00", o1),
        ("B", "40.00", o1),
        ("A", "30.00", o3),
        ("C", "10.00", o2),
    ] {
        put(
            k,
            "shop:orderline",
            tenant,
            &[("sku", text(sku)), ("line_amount", text(amount))],
            &[("line_of", o)],
        );
    }
}

fn ask(metric: &str, group_by: &[&str]) -> Question {
    Question {
        metric: metric.into(),
        group_by: group_by.iter().map(|g| g.to_string()).collect(),
        ..Default::default()
    }
}

fn planned(q: &Question) -> MetricPlan {
    plan(&shop_b(), q).unwrap()
}

fn exec(k: &Kernel, q: &Question) -> Result<Answer, ExecError> {
    run(
        k,
        &alice(),
        None,
        &shop_b(),
        &planned(q),
        &Context::default(),
    )
}

/// `(key values joined by '/', value)` per group, in answer order.
fn table(a: &Answer) -> Vec<(String, String)> {
    a.groups
        .iter()
        .map(|g| {
            let key: Vec<String> = g
                .key
                .iter()
                .map(|(_, v)| match v {
                    Value::Null => "null".to_string(),
                    Value::Text(t) => t.clone(),
                    other => format!("{other:?}"),
                })
                .collect();
            (key.join("/"), g.value.to_string())
        })
        .collect()
}

fn pairs(xs: &[(&str, &str)]) -> Vec<(String, String)> {
    xs.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

/// A plan is the one the ontology gives for its question, or it does not run: each section of a
/// real plan edited in place, the metric id and digest kept, is refused as invalid before any
/// row is read (a zero row budget would refuse a read as rows_read instead).
#[test]
fn a_plan_edited_after_planning_is_refused_before_any_read() {
    use aikoql_kernel::knowledge::metric_plan::{Join, PlanBody};
    let k = mk();
    shop_data(&k, None);
    let q = ask("revenue", &["region"]);
    let good = planned(&q);
    let mut other_q = ask("revenue", &["region"]);
    other_q.filters = vec![QuestionFilter {
        dimension: "region".into(),
        op: FilterOp::Eq,
        value: Literal::Text("EU".into()),
    }];
    other_q.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    let other = planned(&other_q);
    type Edit<'a> = Box<dyn Fn(&mut MetricPlan) + 'a>;
    let edits: Vec<(&str, Edit)> = vec![
        ("group_by", Box::new(|p| p.group_by.clear())),
        ("filters", Box::new(|p| p.filters = other.filters.clone())),
        ("time", Box::new(|p| p.time = other.time.clone())),
        (
            "containers",
            Box::new(|p| {
                if let PlanBody::Base(b) = &mut p.body {
                    for cs in b.containers.values_mut() {
                        *cs = vec!["shop:orderline".into()];
                    }
                }
            }),
        ),
        (
            "columns",
            Box::new(|p| {
                if let PlanBody::Base(b) = &mut p.body {
                    for cols in b.columns.values_mut() {
                        for stored in cols.values_mut() {
                            *stored = "status".into();
                        }
                    }
                }
            }),
        ),
        (
            "joins",
            Box::new(|p| {
                if let PlanBody::Base(b) = &mut p.body {
                    b.joins.push(Join {
                        from: "Order".into(),
                        relationship: "placed_by".into(),
                        to: "Order".into(),
                    });
                }
            }),
        ),
        (
            "reads",
            Box::new(|p| {
                if let PlanBody::Base(b) = &mut p.body {
                    b.reads
                        .entry("Order".into())
                        .or_default()
                        .insert("status".into());
                }
            }),
        ),
        (
            "rates",
            Box::new(|p| {
                if let PlanBody::Base(b) = &mut p.body {
                    b.rates
                        .entry("Order".into())
                        .or_default()
                        .insert("status".into());
                }
            }),
        ),
        (
            "link_columns",
            Box::new(|p| {
                if let PlanBody::Base(b) = &mut p.body {
                    b.link_columns.clear();
                }
            }),
        ),
    ];
    let mut ctx = Context::default();
    ctx.limits.max_rows_read = 0;
    for (section, edit) in &edits {
        let mut forged = good.clone();
        edit(&mut forged);
        assert_ne!(forged, good, "{section}: the edit changed nothing");
        assert_eq!(
            (forged.metric.as_str(), forged.digest.as_str()),
            (good.metric.as_str(), good.digest.as_str())
        );
        match run(&k, &alice(), None, &shop_b(), &forged, &ctx) {
            Err(ExecError::Invalid(_)) => {}
            other => panic!("{section}: {other:?}"),
        }
    }
    // the unedited plan still runs
    assert!(exec(&k, &q).is_ok());
}

/// `shop_b` published in `tenant`: the definition as stored, and the (koid, version) naming it.
fn published(k: &Kernel, tenant: Option<&str>) -> (OntologyDef, (KOID, u64)) {
    publish_as(k, tenant, None, 0, &shop_b())
}

/// `def` published in `tenant`, as a new ontology or as the next version of `koid`.
fn publish_as(
    k: &Kernel,
    tenant: Option<&str>,
    koid: Option<KOID>,
    expected_version: u64,
    def: &OntologyDef,
) -> (OntologyDef, (KOID, u64)) {
    let admin = KnowledgeContext::new(Subject::with_roles("alice", &["admin"]));
    let p = try_publish(k, tenant, koid, expected_version, def).expect("published");
    let ko = k.get(admin, &p.koid).unwrap();
    (OntologyDef::from_ko(&ko).unwrap(), (p.koid, p.version))
}

fn try_publish(
    k: &Kernel,
    tenant: Option<&str>,
    koid: Option<KOID>,
    expected_version: u64,
    def: &OntologyDef,
) -> KResult<aikoql_kernel::knowledge::governance::Published> {
    use aikoql_kernel::knowledge::governance::{DecisionInput, Publication};
    let admin = KnowledgeContext::new(Subject::with_roles("alice", &["admin"]));
    k.publish_ontology(Publication {
        context: admin.clone(),
        koid,
        expected_version,
        metadata: Metadata {
            type_name: aikoql_kernel::knowledge::ontology::ONTOLOGY_TYPE.into(),
            tenant: tenant.map(String::from),
            schema_version: 1,
            tags: vec![],
        },
        properties: def.to_property_map(),
        security: None,
        note: None,
        decision: DecisionInput {
            kind: "publish".into(),
            policy: "direct".into(),
            policy_version: 1,
            rationale: Some("metric tests".into()),
            evidence: vec![],
            evidence_versions: Default::default(),
            expected_policy_generation: None,
            proposal: None,
        },
        dependents: vec![],
        dependents_truncated: false,
        rolled_back_from: None,
        idempotency_key: None,
    })
}

/// Red team F4: publication refuses a derived metric nested past the bound (ONT-GRAPH-003), and
/// accepts one at it.
#[test]
fn publication_refuses_a_derived_metric_nested_past_the_bound() {
    let chain = |n: usize| {
        let mut d = shop_b();
        let mut m = metric(
            "c1",
            agg(
                aikoql_kernel::knowledge::metric::AggFunc::Count,
                prop("Order", "status"),
            ),
            Aggregation::Additive,
        );
        m.status = DefinitionStatus::Published;
        m.time = ontology_shop::timed("Order", "placed_at");
        d.metrics.push(m);
        for i in 2..=n {
            let mut m = metric(
                &format!("c{i}"),
                MetricExpr::Arith {
                    op: aikoql_kernel::knowledge::metric::ArithOp::Add,
                    left: Box::new(MetricExpr::Metric(format!("c{}", i - 1))),
                    right: Box::new(MetricExpr::Metric(format!("c{}", i - 1))),
                },
                Aggregation::Derived,
            );
            m.status = DefinitionStatus::Published;
            m.on_empty = Some(OnEmpty::Zero);
            d.metrics.push(m);
        }
        d
    };
    let k = mk();
    let refused = try_publish(&k, None, None, 0, &chain(65)).expect_err("65 deep");
    assert!(refused.to_string().contains("ONT-GRAPH-003"), "{refused}");
    try_publish(&k, None, None, 0, &chain(64)).expect("64 deep");
}

/// The ontology an answer names is the stored version its definition was read from, in the
/// caller's scope and at the snapshot: a caller cannot label an answer with another ontology.
#[test]
fn an_answer_names_only_the_stored_ontology_version_its_definition_came_from() {
    let k = mk();
    shop_data(&k, None);
    let before = k.snapshot_now();
    let (def, (koid, version)) = published(&k, None);
    let (_, foreign) = published(&k, Some("acme"));
    let s = k.snapshot_now();
    let q = ask("revenue", &[]);
    let named = |ontology, snapshot| Context {
        ontology: Some(ontology),
        snapshot: Some(snapshot),
        ..Default::default()
    };
    let mut other = def.clone();
    other.version = "not what was published".into();
    for (why, d, ctx) in [
        (
            "a made-up koid",
            &def,
            named((KOID::from_bytes([7; 16]), 1), s),
        ),
        ("another version", &def, named((koid, version + 1), s)),
        ("another tenant's ontology", &def, named(foreign, s)),
        (
            "a snapshot before it was published",
            &def,
            named((koid, version), before),
        ),
        (
            "a definition it does not hold",
            &other,
            named((koid, version), s),
        ),
    ] {
        match query(&k, &alice(), None, d, &q, &ctx) {
            Err(ExecError::Invalid(_)) => {}
            r => panic!("{why}: {r:?}"),
        }
    }
    let a = query(&k, &alice(), None, &def, &q, &named((koid, version), s)).unwrap();
    assert_eq!(a.provenance.ontology, Some((koid, version)));
    // a later publication moves the active version: each version answers only where it was
    // the active one (red team F5/F6), and only with its own definition
    let mut next = def.clone();
    next.version = "2".into();
    let (next, (_, v2)) = publish_as(&k, None, Some(koid), version, &next);
    let later = k.snapshot_now();
    let a = query(&k, &alice(), None, &next, &q, &named((koid, v2), later)).unwrap();
    assert_eq!(a.provenance.ontology, Some((koid, v2)));
    let a = query(&k, &alice(), None, &def, &q, &named((koid, version), s)).unwrap();
    assert_eq!(a.provenance.ontology, Some((koid, version)));
    // an earlier version after it was replaced, the wrong definition for either version, or
    // the later version at a snapshot before it
    for (d, v, at) in [
        (&def, version, later),
        (&next, version, later),
        (&def, v2, later),
        (&next, v2, s),
    ] {
        match query(&k, &alice(), None, d, &q, &named((koid, v), at)) {
            Err(ExecError::Invalid(_)) => {}
            r => panic!("version {v}: {r:?}"),
        }
    }
}

/// One ontology version and one row snapshot: given a snapshot, every row is read at it and the
/// provenance names it with the ontology the caller read; a later write is not seen, and a
/// snapshot the kernel has not reached yet is refused.
#[test]
fn a_query_reads_its_rows_at_the_snapshot_it_is_given() {
    let k = mk();
    shop_data(&k, None);
    let (def, named) = published(&k, None);
    let s = k.snapshot_now();
    put(
        &k,
        "shop:order",
        None,
        &[
            ("amount", text("1000.00")),
            ("status", text("paid")),
            ("placed_at", text("2026-01-11T12:00:00Z")),
        ],
        &[],
    );
    let q = ask("revenue", &[]);
    let at = Context {
        snapshot: Some(s),
        ontology: Some(named),
        ..Default::default()
    };
    let a = query(&k, &alice(), None, &def, &q, &at).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("", "200.00")]),
        "the later order is not seen"
    );
    assert_eq!(a.provenance.snapshot, s);
    assert_eq!(a.provenance.ontology, Some(named));
    let now = query(&k, &alice(), None, &def, &q, &Context::default()).unwrap();
    assert_eq!(table(&now), pairs(&[("", "1200.00")]));
    assert!(now.provenance.snapshot > s);
    let ahead = Context {
        snapshot: Some(k.snapshot_now() + (1 << 40)),
        ..Default::default()
    };
    match query(&k, &alice(), None, &def, &q, &ahead) {
        Err(ExecError::Invalid(_)) => {}
        other => panic!("{other:?}"),
    }
}

/// A paid order the snapshot tests change after pinning.
fn paid_order(k: &Kernel) -> KOID {
    put(
        k,
        "shop:order",
        None,
        &[
            ("amount", text("7.00")),
            ("status", text("paid")),
            ("placed_at", text("2026-01-12T12:00:00Z")),
        ],
        &[],
    )
}

fn at(s: u64) -> Context<'static> {
    Context {
        snapshot: Some(s),
        ..Default::default()
    }
}

/// A soft delete after the snapshot keeps the order in the answer at the snapshot: the type
/// index keeps its entry and the read at the snapshot finds the version before the delete.
/// A snapshot taken before a restart reads the same rows after it: a write after the reopen
/// commits after the snapshot. The clock moves on across the restart, as a wall clock does; a
/// clock that stands still or steps back across a restart is a known residual (a snapshot is a
/// timestamp, not a persisted pin).
#[test]
fn a_snapshot_taken_before_a_restart_answers_the_same_after_it() {
    let store: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(store.clone(), clock.clone(), 0xC0FFEE).unwrap();
    shop_data(&k, None);
    let s = k.snapshot_now();
    let q = ask("revenue", &[]);
    let before = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    drop(k);
    clock.tick(1);
    let k = Kernel::open(store, clock, 0xC0FFEE).unwrap();
    paid_order(&k);
    let after = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    assert_eq!(
        table(&after),
        table(&before),
        "a write after the restart was seen"
    );
    let now = query(&k, &alice(), None, &shop_b(), &q, &Context::default()).unwrap();
    assert_ne!(table(&now), table(&before), "the write is seen now");
}

#[test]
fn a_delete_after_the_snapshot_is_not_seen_by_an_answer_at_it() {
    let k = mk();
    shop_data(&k, None);
    let x = paid_order(&k);
    let s = k.snapshot_now();
    let q = ask("revenue", &[]);
    let before = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    k.forget(alice(), &x, ForgetMode::Tombstone, None, None)
        .unwrap();
    let after = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    assert_eq!(table(&after), table(&before), "the delete was seen");
    let now = query(&k, &alice(), None, &shop_b(), &q, &Context::default()).unwrap();
    assert_ne!(table(&now), table(&before), "the delete is seen now");
}

/// A legal erasure removes the record and its history: no answer counts it again, even at a
/// snapshot taken before the erase.
#[test]
fn an_erasure_after_the_snapshot_removes_the_row_from_an_answer_at_it() {
    let k = mk();
    shop_data(&k, None);
    let s0 = k.snapshot_now();
    let x = paid_order(&k);
    let s = k.snapshot_now();
    let q = ask("revenue", &[]);
    let without = query(&k, &alice(), None, &shop_b(), &q, &at(s0)).unwrap();
    k.forget(alice(), &x, ForgetMode::Erase, None, None)
        .unwrap();
    let erased = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    assert_eq!(
        table(&erased),
        table(&without),
        "the erased row was counted"
    );
}

/// An object whose type changed after the snapshot is still counted under its old type at the
/// snapshot, also after the derived indexes are rebuilt from the heads.
#[test]
fn a_type_change_after_the_snapshot_is_not_seen_even_after_an_index_rebuild() {
    let k = mk();
    shop_data(&k, None);
    let x = paid_order(&k);
    let s = k.snapshot_now();
    let q = ask("revenue", &[]);
    let before = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    let mut req = RememberRequest::update(
        alice(),
        x,
        Metadata {
            type_name: "shop:refund".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties.insert("amount".into(), text("7.00"));
    k.remember(req).unwrap();
    let after = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    assert_eq!(table(&after), table(&before), "the type change was seen");
    k.rebuild_derived_indexes().unwrap();
    let rebuilt = query(&k, &alice(), None, &shop_b(), &q, &at(s)).unwrap();
    assert_eq!(
        table(&rebuilt),
        table(&before),
        "the rebuild dropped an object the snapshot holds"
    );
    for ty in ["shop:order", "shop:refund"] {
        assert!(
            k.type_koids(ty).unwrap().contains(&x),
            "the rebuild lost the {ty} entry"
        );
    }
    let now = query(&k, &alice(), None, &shop_b(), &q, &Context::default()).unwrap();
    assert_ne!(table(&now), table(&before), "the type change is seen now");
}

#[test]
fn revenue_by_region_keeps_a_row_with_no_edge_under_a_null_region() {
    let k = mk();
    shop_data(&k, None);
    let a = exec(&k, &ask("revenue", &["region"])).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("EU", "150.00"), ("IN", "30.00"), ("null", "20.00")])
    );
    assert_eq!(a.groups[0].key[0].0, "region");
    // the groups add up to the ungrouped total
    let all = exec(&k, &ask("revenue", &[])).unwrap();
    assert_eq!(table(&all), pairs(&[("", "200.00")]));
}

#[test]
fn joins_reach_two_hops_and_an_aggregate_filter_reads_the_joined_class() {
    let k = mk();
    shop_data(&k, None);
    // line revenue counts lines of paid orders only: SKU-C sits on a cancelled order, so its
    // group has no facts and is not listed
    let a = exec(&k, &ask("line_revenue", &["sku"])).unwrap();
    assert_eq!(table(&a), pairs(&[("A", "90.00"), ("B", "40.00")]));
    let a = exec(&k, &ask("line_revenue", &["region"])).unwrap();
    assert_eq!(table(&a), pairs(&[("EU", "100.00"), ("IN", "30.00")]));
}

#[test]
fn a_time_grain_groups_by_the_bucket_s_start_and_a_window_is_half_open() {
    let k = mk();
    shop_data(&k, None);
    let mut q = ask("revenue", &[]);
    q.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    let a = exec(&k, &q).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("2026-01-01", "150.00"), ("2026-02-01", "50.00")])
    );
    assert_eq!(a.groups[0].key[0].0, "time");
    q.time = Some(TimeWindow {
        from: Some("2026-02-01".into()),
        to: Some("2026-03-01".into()),
        grain: None,
    });
    assert_eq!(table(&exec(&k, &q).unwrap()), pairs(&[("", "50.00")]));
    // the end is excluded: up to Feb 5 is only Feb 3
    q.time = Some(TimeWindow {
        from: Some("2026-02-01".into()),
        to: Some("2026-02-05".into()),
        grain: None,
    });
    assert_eq!(table(&exec(&k, &q).unwrap()), pairs(&[("", "30.00")]));
}

#[test]
fn a_question_filter_keeps_only_matching_rows() {
    let k = mk();
    shop_data(&k, None);
    let mut q = ask("revenue", &[]);
    q.filters = vec![QuestionFilter {
        dimension: "region".into(),
        op: FilterOp::Eq,
        value: Literal::Text("EU".into()),
    }];
    assert_eq!(table(&exec(&k, &q).unwrap()), pairs(&[("", "150.00")]));
    // a filter value of the wrong kind is an invalid question
    q.filters[0].value = Literal::Int(7);
    assert!(matches!(exec(&k, &q), Err(ExecError::Invalid(_))));
}

#[test]
fn an_empty_container_gives_on_empty_for_an_ungrouped_question() {
    let k = mk();
    let a = exec(&k, &ask("revenue", &[])).unwrap();
    assert_eq!(table(&a), pairs(&[("", "0.00")]));
    assert_eq!(a.groups[0].rows, 0);
    // grouped, no facts means no groups
    assert!(exec(&k, &ask("revenue", &["region"]))
        .unwrap()
        .groups
        .is_empty());
}

#[test]
fn a_row_with_two_edges_for_one_join_is_an_error_never_a_double_count() {
    let k = mk();
    shop_data(&k, None);
    let c = put(&k, "shop:customer", None, &[("region", text("US"))], &[]);
    let d = put(&k, "shop:customer", None, &[("region", text("US"))], &[]);
    put(
        &k,
        "shop:order",
        None,
        &[
            ("amount", text("5.00")),
            ("placed_at", text("2026-01-01T00:00:00Z")),
        ],
        &[("placed_by", c), ("placed_by", d)],
    );
    match exec(&k, &ask("revenue", &["region"])) {
        Err(ExecError::ManyEdges {
            class,
            relationship,
        }) => assert_eq!(
            (class.as_str(), relationship.as_str()),
            ("Order", "placed_by")
        ),
        other => panic!("{other:?}"),
    }
    // an ungrouped question follows no join, so the second edge does not matter
    assert!(exec(&k, &ask("revenue", &[])).is_ok());
}

#[test]
fn each_tenant_sees_only_its_rows_and_nothing_of_the_other() {
    let k = mk();
    shop_data(&k, Some("acme"));
    put(
        &k,
        "shop:order",
        Some("globex"),
        &[
            ("amount", text("999.00")),
            ("placed_at", text("2026-01-01T00:00:00Z")),
        ],
        &[],
    );
    // the service layer pins the caller to the tenant its token carries
    let in_tenant = |t: &str| {
        run(
            &k,
            &alice().in_tenant(t),
            Some(t),
            &shop_b(),
            &planned(&ask("revenue", &[])),
            &Context::default(),
        )
        .unwrap()
    };
    assert_eq!(table(&in_tenant("acme")), pairs(&[("", "200.00")]));
    assert_eq!(table(&in_tenant("globex")), pairs(&[("", "999.00")]));
    let a = in_tenant("acme");
    assert_eq!(a.groups[0].rows, 4, "only acme's four orders are counted");
}

#[test]
fn a_column_hidden_from_the_caller_refuses_before_any_read() {
    let k = mk();
    shop_data(&k, None);
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in [
        ("name", text("hide-amount")),
        ("effect", text("deny")),
        ("principal", text("alice")),
        ("action", text("read")),
        ("resource_type", text("shop:order")),
        ("properties", Value::List(vec![text("amount")])),
    ] {
        req.properties.insert(key.into(), v);
    }
    k.remember(req).unwrap();
    match exec(&k, &ask("revenue", &[])) {
        Err(ExecError::Refused(f)) => {
            assert_eq!(f[0].category, Category::SourceInaccessible);
            assert!(!f[0].message.contains("amount"), "{}", f[0].message);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_rows_read_budget_refuses_past_its_limit_and_passes_at_it() {
    let k = mk();
    shop_data(&k, None);
    let at = |n: usize| {
        run(
            &k,
            &alice(),
            None,
            &shop_b(),
            &planned(&ask("revenue", &[])),
            &Context {
                limits: Limits {
                    max_rows_read: n,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    // four orders are read
    assert!(at(4).is_ok());
    match at(3) {
        Err(ExecError::RowsRead { limit }) => assert_eq!(limit, 3),
        other => panic!("{other:?}"),
    }
    // by region also reads the two customers the edges reach (cached once each)
    let by_region = |n: usize| {
        run(
            &k,
            &alice(),
            None,
            &shop_b(),
            &planned(&ask("revenue", &["region"])),
            &Context {
                limits: Limits {
                    max_rows_read: n,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    assert!(by_region(6).is_ok());
    assert!(matches!(by_region(5), Err(ExecError::RowsRead { .. })));
}

#[test]
fn a_derived_metric_combines_its_parts_per_group() {
    let k = mk();
    shop_data(&k, None);
    // aov = revenue / order_count: 200.00 over four orders
    let a = exec(&k, &ask("aov", &[])).unwrap();
    assert_eq!(table(&a), pairs(&[("", "50.000000")]));
    assert_eq!(a.groups[0].rows, 4, "the most rows any part counted");
}

#[test]
fn a_caller_scoped_to_one_tenant_may_not_name_another() {
    let k = mk();
    shop_data(&k, Some("acme"));
    let mut bob = alice();
    bob.tenant = Some("globex".into());
    let p = planned(&ask("revenue", &[]));
    assert!(matches!(
        run(&k, &bob, Some("acme"), &shop_b(), &p, &Context::default()),
        Err(ExecError::Invalid(_))
    ));
    // with no tenant named, the caller's own scope applies: globex has no orders
    let a = run(&k, &bob, None, &shop_b(), &p, &Context::default()).unwrap();
    assert_eq!(table(&a), pairs(&[("", "0.00")]));
}

/// Every string an error shows a surface: its Debug form, its code and its findings.
fn shown(e: &ExecError) -> String {
    format!("{e:?} {} {:?}", e.code(), e.findings())
}

#[test]
fn naming_a_tenant_never_widens_an_unscoped_caller() {
    // an unscoped caller without the admin role may act in no tenant: naming one is refused before
    // any work, the same whether the tenant exists or not, so neither the answer, the cap nor the
    // deadline says how much it holds (stage 3 HIGH-1)
    let (k, reads) = counted();
    shop_data(&k, Some("acme"));
    let p = planned(&ask("revenue", &[]));
    let clock = ManualClock::new(0);
    let ctx = Context {
        limits: Limits {
            max_index_entries: 1,
            deadline_ms: Some(1),
            ..Default::default()
        },
        clock: Some(&clock),
        ..Default::default()
    };
    let (whole, entries, _) = reads.now();
    let acme = run(&k, &alice(), Some("acme"), &shop_b(), &p, &ctx).unwrap_err();
    let ghost = run(&k, &alice(), Some("no-such-tenant"), &shop_b(), &p, &ctx).unwrap_err();
    let (whole2, entries2, _) = reads.now();
    assert_eq!((whole2, entries2), (whole, entries), "an index was read");
    assert!(matches!(acme, ExecError::Invalid(_)), "{acme:?}");
    assert_eq!(shown(&acme), shown(&ghost));
    assert!(!shown(&acme).contains("acme"));
    // the index budget a lookup uses refuses the same way, reading nothing
    let s = k.snapshot_now();
    for named in ["acme", "no-such-tenant"] {
        let mut b = IndexBudget::start(&Limits::default(), None);
        let e = b
            .scan_at(&k, &alice(), "shop:order", Some(named), s)
            .unwrap_err();
        assert!(matches!(e, ExecError::Invalid(_)), "{e:?}");
    }
    assert_eq!(reads.now().1, entries, "the budget read an index");
    let a = run(&k, &alice(), None, &shop_b(), &p, &Context::default()).unwrap();
    assert_eq!(table(&a), pairs(&[("", "0.00")]));
    // an unscoped admin reads every tenant; naming one narrows to it
    put(
        &k,
        "shop:order",
        Some("globex"),
        &[
            ("amount", text("999.00")),
            ("placed_at", text("2026-01-01T00:00:00Z")),
        ],
        &[],
    );
    let root = Subject::with_roles("root", &["admin"]);
    let a = run(&k, &root, Some("acme"), &shop_b(), &p, &Context::default()).unwrap();
    assert_eq!(table(&a), pairs(&[("", "200.00")]));
}

/// A role record: the admin role is held directly or inherited (a role, never a name).
fn role(k: &Kernel, name: &str, parents: &[&str]) {
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:role".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    req.properties.insert("name".into(), text(name));
    req.properties.insert(
        "parents".into(),
        Value::List(parents.iter().map(|p| text(p)).collect()),
    );
    k.remember(req).unwrap();
}

#[test]
fn the_index_budget_never_walks_a_foreign_tenant_and_inherited_admin_still_names_one() {
    let k = mk();
    shop_data(&k, Some("acme"));
    role(&k, "ops", &["admin"]);
    let p = planned(&ask("revenue", &[]));
    let s = k.snapshot_now();
    // a caller scoped to one tenant may not walk another's index, existing or not
    let mut bob = alice();
    bob.tenant = Some("globex".into());
    for named in ["acme", "no-such-tenant"] {
        let mut b = IndexBudget::start(&Limits::default(), None);
        let e = b
            .scan_at(&k, &bob, "shop:order", Some(named), s)
            .unwrap_err();
        assert!(matches!(e, ExecError::Invalid(_)), "{e:?}");
    }
    // an unscoped caller whose admin is inherited names a tenant as a direct admin does
    let ops = Subject::with_roles("ops-ann", &["ops"]);
    let a = run(&k, &ops, Some("acme"), &shop_b(), &p, &Context::default()).unwrap();
    assert_eq!(table(&a), pairs(&[("", "200.00")]));
}

#[test]
fn the_rows_read_limit_counts_only_the_caller_s_rows() {
    let k = mk();
    shop_data(&k, Some("acme"));
    put(
        &k,
        "shop:order",
        Some("globex"),
        &[
            ("amount", text("999.00")),
            ("placed_at", text("2026-01-01T00:00:00Z")),
        ],
        &[],
    );
    // globex's order is not acme's to count: a refusal threshold that moved with it would say
    // how many rows another tenant holds
    let acme = alice().in_tenant("acme");
    let p = planned(&ask("revenue", &[]));
    let at = |n: usize| {
        run(
            &k,
            &acme,
            Some("acme"),
            &shop_b(),
            &p,
            &Context {
                limits: Limits {
                    max_rows_read: n,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    assert!(at(4).is_ok());
    assert!(matches!(at(3), Err(ExecError::RowsRead { limit: 3 })));
}

#[test]
fn a_window_of_instants_cuts_inside_a_day() {
    let k = mk();
    shop_data(&k, None);
    let mut q = ask("revenue", &[]);
    // o3 is at 2026-02-03T12:00Z; the window ends before it
    q.time = Some(TimeWindow {
        from: Some("2026-02-03T00:00:00Z".into()),
        to: Some("2026-02-03T12:00:00Z".into()),
        grain: None,
    });
    assert_eq!(table(&exec(&k, &q).unwrap()), pairs(&[("", "0.00")]));
    q.time = Some(TimeWindow {
        from: Some("2026-02-03T12:00:00Z".into()),
        to: Some("2026-02-03T12:00:01Z".into()),
        grain: None,
    });
    assert_eq!(table(&exec(&k, &q).unwrap()), pairs(&[("", "30.00")]));
}

/// Run `revenue` grouped by `group_by` (and `time`) under `limits` on `clock`.
fn under(
    k: &Kernel,
    group_by: &[&str],
    time: Option<TimeWindow>,
    limits: Limits,
    clock: Option<&dyn Clock>,
) -> Result<Answer, ExecError> {
    let mut q = ask("revenue", group_by);
    q.time = time;
    let ctx = Context {
        limits,
        clock,
        ..Default::default()
    };
    run(k, &alice(), None, &shop_b(), &planned(&q), &ctx)
}

#[test]
fn the_groups_limit_passes_at_the_count_and_refuses_one_below() {
    let k = mk();
    shop_data(&k, None);
    let a = under(&k, &["region"], None, Limits::default(), None).unwrap();
    assert_eq!(a.usage.groups, 3);
    let at = |n| {
        let limits = Limits {
            max_groups: n,
            ..Default::default()
        };
        under(&k, &["region"], None, limits, None)
    };
    assert!(at(3).is_ok());
    assert!(matches!(at(2), Err(ExecError::Groups { limit: 2 })));
}

#[test]
fn rows_the_window_drops_are_never_grouped_or_held() {
    let k = mk();
    shop_data(&k, None);
    // February by month is one group: January's rows must not open a group of their own
    let feb = TimeWindow {
        from: Some("2026-02-01".into()),
        to: Some("2026-03-01".into()),
        grain: Some("month".into()),
    };
    let limits = Limits {
        max_groups: 1,
        max_rows_per_group: 2,
        ..Default::default()
    };
    let a = under(&k, &[], Some(feb), limits, None).unwrap();
    assert_eq!(table(&a), pairs(&[("2026-02-01", "50.00")]));
}

#[test]
fn the_rows_per_group_limit_passes_at_the_largest_group_and_refuses_one_below() {
    let k = mk();
    shop_data(&k, None);
    // EU holds o1 and o2
    let a = under(&k, &["region"], None, Limits::default(), None).unwrap();
    assert_eq!(a.usage.max_group_rows, 2);
    let at = |n| {
        let limits = Limits {
            max_rows_per_group: n,
            ..Default::default()
        };
        under(&k, &["region"], None, limits, None)
    };
    assert!(at(2).is_ok());
    assert!(matches!(at(1), Err(ExecError::GroupRows { limit: 1 })));
}

#[test]
fn the_bytes_limit_passes_at_what_was_held_and_refuses_one_below() {
    let k = mk();
    shop_data(&k, None);
    let used = under(&k, &["region"], None, Limits::default(), None)
        .unwrap()
        .usage
        .bytes;
    assert!(used > 0);
    let at = |n| {
        let limits = Limits {
            max_bytes: n,
            ..Default::default()
        };
        under(&k, &["region"], None, limits, None)
    };
    assert!(at(used).is_ok());
    assert!(matches!(at(used - 1), Err(ExecError::Bytes { limit }) if limit == used - 1));
}

/// A clock that reads `start` once, then `start + jump` ever after.
struct Jump {
    calls: std::sync::atomic::AtomicU64,
    jump: u64,
}

impl Clock for Jump {
    fn millis(&self) -> u64 {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            1_000
        } else {
            1_000 + self.jump
        }
    }
}

#[test]
fn the_deadline_is_timed_on_the_given_clock_and_checked_while_reading() {
    let k = mk();
    shop_data(&k, None);
    let at = |deadline: u64, jump: u64| {
        let clock = Jump {
            calls: Default::default(),
            jump,
        };
        let limits = Limits {
            deadline_ms: Some(deadline),
            ..Default::default()
        };
        under(&k, &["region"], None, limits, Some(&clock))
    };
    // a clock that never moves meets even a zero deadline
    assert!(at(0, 0).is_ok());
    // time that reaches the deadline is within it; one past is not
    assert!(at(1_000, 1_000).is_ok());
    assert!(matches!(
        at(999, 1_000),
        Err(ExecError::Deadline { limit_ms: 999 })
    ));
}

#[test]
fn a_question_may_lower_a_limit_never_raise_it() {
    let server = Limits {
        max_rows_read: 100,
        max_rows_per_group: 50,
        max_groups: 10,
        max_bytes: 1_000,
        deadline_ms: None,
        max_index_entries: 500,
    };
    let asked = Limits {
        max_rows_read: 1_000,
        max_rows_per_group: 5,
        max_groups: 20,
        max_bytes: 10,
        deadline_ms: Some(7),
        max_index_entries: 500,
    };
    assert_eq!(
        server.lower(&asked),
        Limits {
            max_rows_read: 100,
            max_rows_per_group: 5,
            max_groups: 10,
            max_bytes: 10,
            deadline_ms: Some(7),
            max_index_entries: 500,
        }
    );
    // a server deadline stays when the question asks for none or a longer one
    let server = Limits {
        deadline_ms: Some(30),
        ..server
    };
    let none = Limits {
        deadline_ms: None,
        ..asked.clone()
    };
    assert_eq!(server.lower(&none).deadline_ms, Some(30));
    let longer = Limits {
        deadline_ms: Some(60),
        ..asked
    };
    assert_eq!(server.lower(&longer).deadline_ms, Some(30));
}

#[test]
fn usage_counts_the_rows_read() {
    let k = mk();
    shop_data(&k, None);
    let a = under(&k, &["region"], None, Limits::default(), None).unwrap();
    // four orders and the two customers their edges reach
    assert_eq!(a.usage.rows_read, 6);
}

#[test]
fn the_deadline_stops_a_scan_not_only_the_grouping() {
    let k = mk();
    shop_data(&k, None);
    let clock = Jump {
        calls: Default::default(),
        jump: 1,
    };
    // past the deadline at once and with room for one row: a check only after reading would
    // meet the rows limit first
    let limits = Limits {
        deadline_ms: Some(0),
        max_rows_read: 1,
        ..Default::default()
    };
    assert!(matches!(
        under(&k, &["region"], None, limits, Some(&clock)),
        Err(ExecError::Deadline { limit_ms: 0 })
    ));
}

#[test]
fn join_targets_are_charged_as_held_bytes() {
    let k = mk();
    shop_data(&k, None);
    let bytes = |g: &[&str]| {
        under(&k, g, None, Limits::default(), None)
            .unwrap()
            .usage
            .bytes
    };
    assert!(bytes(&["region"]) > bytes(&[]));
}

fn ratio(id: &str, num: &str, den: &str) -> MetricDef {
    let mut m = metric(
        id,
        MetricExpr::Arith {
            op: aikoql_kernel::knowledge::metric::ArithOp::Div,
            left: Box::new(MetricExpr::Metric(num.into())),
            right: Box::new(MetricExpr::Metric(den.into())),
        },
        Aggregation::Derived,
    );
    m.status = DefinitionStatus::Published;
    m.on_empty = Some(OnEmpty::Zero);
    m
}

/// Revenue of cancelled orders: only EU has one.
fn cancelled_revenue() -> MetricDef {
    let mut m = shop_b()
        .metrics
        .into_iter()
        .find(|m| m.id == "revenue")
        .unwrap();
    m.id = "cancelled_revenue".into();
    m.name = "cancelled_revenue".into();
    m.aliases.clear();
    if let MetricExpr::Agg { filter, .. } = &mut m.expression {
        *filter = Some(Box::new(MetricExpr::Compare {
            op: aikoql_kernel::knowledge::metric::CmpOp::Eq,
            left: Box::new(MetricExpr::Property {
                class: "Order".into(),
                property: "status".into(),
            }),
            right: Box::new(MetricExpr::Literal {
                value: Literal::Text("cancelled".into()),
                unit: None,
                currency: None,
            }),
        }));
    }
    m
}

fn with(metrics: Vec<MetricDef>) -> OntologyDef {
    let mut d = shop_b();
    d.metrics.push(cancelled_revenue());
    d.metrics.extend(metrics);
    d
}

fn run_on(k: &Kernel, d: &OntologyDef, q: &Question, ctx: &Context) -> Result<Answer, ExecError> {
    let p = plan(d, q).unwrap_or_else(|e| panic!("{e:?}"));
    run(k, &alice(), None, d, &p, ctx)
}

#[test]
fn a_part_missing_from_a_group_takes_its_own_on_empty() {
    let k = mk();
    shop_data(&k, None);
    let d = with(vec![ratio(
        "cancelled_share",
        "cancelled_revenue",
        "revenue",
    )]);
    // only EU has a cancelled order: elsewhere the part takes its zero, over revenue's value
    let a = run_on(
        &k,
        &d,
        &ask("cancelled_share", &["region"]),
        &Context::default(),
    )
    .unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("EU", "0.333333"), ("IN", "0.000000"), ("null", "0.000000")])
    );
}

/// PR #78 review, zero facts over a derived metric: a group where one part has no facts is
/// listed, that part taking its own on_empty and the group's rows and facts coming from the part
/// that has them; a group where no part has facts is not listed; an ungrouped question with no
/// facts at all is one group with rows 0 holding the derived metric's own on_empty.
#[test]
fn a_derived_metric_with_a_part_that_has_no_facts_keeps_on_empty_rows_and_groups_consistent() {
    let k = mk();
    shop_data(&k, None);
    let d = with(vec![ratio(
        "cancelled_share",
        "cancelled_revenue",
        "revenue",
    )]);
    let a = run_on(
        &k,
        &d,
        &ask("cancelled_share", &["region"]),
        &Context::default(),
    )
    .unwrap();
    let seen: Vec<(String, String, usize, usize)> = a
        .groups
        .iter()
        .map(|g| {
            (
                format!("{:?}", g.key[0].1),
                g.value.to_string(),
                g.rows,
                g.facts,
            )
        })
        .collect();
    let row =
        |r: &str, v: &str, rows: usize, facts: usize| (r.to_string(), v.to_string(), rows, facts);
    assert_eq!(
        seen,
        vec![
            row("Text(\"EU\")", "0.333333", 2, 2),
            // no cancelled order in IN: that part is 0 (its on_empty), revenue's row is the group's
            row("Text(\"IN\")", "0.000000", 1, 1),
            row("Null", "0.000000", 1, 1),
        ]
    );
    let nowhere = |group_by: &[&str]| {
        let mut q = ask("cancelled_share", group_by);
        q.filters = vec![QuestionFilter {
            dimension: "region".into(),
            op: FilterOp::Eq,
            value: Literal::Text("APAC".into()),
        }];
        q
    };
    let a = run_on(&k, &d, &nowhere(&["region"]), &Context::default()).unwrap();
    assert!(
        a.groups.is_empty(),
        "a group no part has facts in is not listed"
    );
    let a = run_on(&k, &d, &nowhere(&[]), &Context::default()).unwrap();
    assert_eq!(
        (
            a.groups.len(),
            a.groups[0].value.to_string(),
            a.groups[0].rows,
            a.groups[0].facts
        ),
        (1, "0.000000".to_string(), 0, 0)
    );
    // a group a row formed but whose only row fails the metric's filter has no facts and is
    // not listed: only EU has a cancelled order
    let a = run_on(
        &k,
        &d,
        &ask("cancelled_revenue", &["region"]),
        &Context::default(),
    )
    .unwrap();
    assert_eq!(table(&a), pairs(&[("EU", "50.00")]));
    // a derived group's facts are the most any part has, whichever part comes last: the part
    // with fewer facts is named to sort after revenue
    let mut zz = cancelled_revenue();
    zz.id = "zz_cancelled".into();
    let per = with(vec![zz, ratio("per_cancelled", "revenue", "zz_cancelled")]);
    let a = run_on(
        &k,
        &per,
        &ask("per_cancelled", &["region"]),
        &Context::default(),
    )
    .unwrap();
    assert_eq!(
        (a.groups[0].rows, a.groups[0].facts),
        (2, 2),
        "EU: revenue's two rows"
    );
    // the derived metric's own on_empty decides it, not its parts' (0 / 0 would be null)
    let mut null_share = ratio("cancelled_share", "cancelled_revenue", "revenue");
    null_share.on_empty = Some(OnEmpty::Null);
    let d = with(vec![null_share]);
    let a = run_on(&k, &d, &nowhere(&[]), &Context::default()).unwrap();
    assert_eq!(a.groups[0].value.to_string(), "null");
}

#[test]
fn a_zero_divisor_gives_null_never_an_error() {
    let k = mk();
    shop_data(&k, None);
    let d = with(vec![ratio("per_cancelled", "revenue", "cancelled_revenue")]);
    let a = run_on(
        &k,
        &d,
        &ask("per_cancelled", &["region"]),
        &Context::default(),
    )
    .unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("EU", "3.000000"), ("IN", "null"), ("null", "null")])
    );
    // a null from a zero divisor says why, once per group
    use aikoql_kernel::knowledge::metric_eval::EvalWarning;
    let warnings: Vec<&Vec<EvalWarning>> = a.groups.iter().map(|g| &g.warnings).collect();
    assert_eq!(
        warnings,
        vec![
            &vec![],
            &vec![EvalWarning::DivisionByZero],
            &vec![EvalWarning::DivisionByZero]
        ]
    );
}

#[test]
fn a_column_hidden_in_any_part_refuses_the_derived_metric() {
    let k = mk();
    shop_data(&k, None);
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    // order_count reads Order.status; revenue does not
    for (key, v) in [
        ("name", text("hide-status")),
        ("effect", text("deny")),
        ("principal", text("alice")),
        ("action", text("read")),
        ("resource_type", text("shop:order")),
        ("properties", Value::List(vec![text("status")])),
    ] {
        req.properties.insert(key.into(), v);
    }
    k.remember(req).unwrap();
    assert!(matches!(
        exec(&k, &ask("aov", &[])),
        Err(ExecError::Refused(_))
    ));
}

#[test]
fn a_plan_whose_part_changed_since_planning_is_refused() {
    let k = mk();
    shop_data(&k, None);
    let p = planned(&ask("aov", &[]));
    let mut d = shop_b();
    d.metrics
        .iter_mut()
        .find(|m| m.id == "revenue")
        .unwrap()
        .description = Some("changed".into());
    assert!(matches!(
        run(&k, &alice(), None, &d, &p, &Context::default()),
        Err(ExecError::Invalid(_))
    ));
    // and a base metric changed since planning
    let p = planned(&ask("revenue", &[]));
    assert!(matches!(
        run(&k, &alice(), None, &d, &p, &Context::default()),
        Err(ExecError::Invalid(_))
    ));
}

#[test]
fn every_part_draws_on_one_rows_budget() {
    let k = mk();
    shop_data(&k, None);
    // each part reads the four orders itself
    let at = |n: usize| {
        let ctx = Context {
            limits: Limits {
                max_rows_read: n,
                ..Default::default()
            },
            ..Default::default()
        };
        run(
            &k,
            &alice(),
            None,
            &shop_b(),
            &planned(&ask("aov", &[])),
            &ctx,
        )
    };
    assert!(at(8).is_ok());
    assert!(matches!(at(7), Err(ExecError::RowsRead { limit: 7 })));
}

/// A clock whose `at`-th reading writes one more order: a write made while the query runs.
struct WriteOnRead {
    k: Arc<Kernel>,
    calls: std::sync::atomic::AtomicU64,
    at: u64,
}

impl Clock for WriteOnRead {
    fn millis(&self) -> u64 {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == self.at {
            put(
                &self.k,
                "shop:order",
                None,
                &[
                    ("amount", text("1000.00")),
                    ("status", text("paid")),
                    ("placed_at", text("2026-01-02T00:00:00Z")),
                ],
                &[],
            );
        }
        1_000
    }
}

#[test]
fn every_part_reads_one_snapshot_and_a_write_during_the_query_is_not_seen() {
    let k = Arc::new(mk());
    shop_data(&k, None);
    // reading 0 starts the timer, 1 follows the re-plan, 2-4 come before each of the three plan
    // nodes is prepared, and 5 is the first part's first read: the write lands after the
    // snapshot is pinned and before the second part lists its rows
    let clock = WriteOnRead {
        k: k.clone(),
        calls: Default::default(),
        at: 5,
    };
    let ctx = Context {
        clock: Some(&clock),
        ..Default::default()
    };
    let a = run(
        &k,
        &alice(),
        None,
        &shop_b(),
        &planned(&ask("aov", &[])),
        &ctx,
    )
    .unwrap();
    assert_eq!(table(&a), pairs(&[("", "50.000000")]));
    assert!(clock.calls.load(std::sync::atomic::Ordering::SeqCst) > 1);
    // the write did happen: a new query sees it
    let a = exec(&k, &ask("order_count", &[])).unwrap();
    assert_eq!(table(&a), pairs(&[("", "5")]));
}

#[test]
fn evaluating_a_derived_metric_over_rows_is_an_error_never_a_panic() {
    use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError};
    assert!(matches!(
        evaluate(&shop_b(), "aov", &[], &EvalEnv::default()),
        Err(EvalError::MetricReference(_))
    ));
}

// ---- one evaluation state per query: rates are looked up once per (currency, local day) ----

fn convert() -> MetricExpr {
    let t = |s: &str| MetricExpr::Literal {
        value: Literal::Text(s.into()),
        unit: None,
        currency: None,
    };
    MetricExpr::Call {
        function: "convert_currency".into(),
        args: vec![prop("Sale", "price"), t("USD"), t("FxRate")],
    }
}

/// Sales in a per-row currency converted to USD through a dated rate table; the conversion is
/// in the metric's filter (over 50 USD) and in its sum.
fn fx_def() -> OntologyDef {
    let mut d = shop_b();
    class(
        &mut d,
        "Sale",
        &[("price", "Float"), ("code", "Text"), ("at", "DateTime")],
    );
    let price = d.property_defs.get_mut("price").unwrap();
    price.decimal = Some((18, 2));
    price.currency_property = Some("code".into());
    class(
        &mut d,
        "FxRate",
        &[
            ("from_currency", "Text"),
            ("to_currency", "Text"),
            ("rate", "Float"),
            ("effective_from", "Date"),
            ("effective_to", "Date"),
        ],
    );
    d.mappings.push(mapping("Sale", "shop:sale", vec![]));
    d.mappings.push(mapping("FxRate", "shop:fx", vec![]));
    d.dimensions.push(dimension("code", "Sale", "code"));
    let mut m = metric(
        "usd_sales",
        agg(AggFunc::Sum, convert()),
        Aggregation::Additive,
    );
    m.grain = vec![SemanticRef::Class("Sale".into())];
    m.dimensions = vec!["code".into()];
    m.time = Some(TimeSemantics {
        time: SemanticRef::Property {
            class: "Sale".into(),
            property: "at".into(),
        },
        timezone: "UTC".into(),
    });
    m.filters = vec![MetricExpr::Compare {
        op: aikoql_kernel::knowledge::metric::CmpOp::Gt,
        left: Box::new(convert()),
        right: Box::new(MetricExpr::Literal {
            value: Literal::Decimal("50".into()),
            unit: None,
            currency: Some("USD".into()),
        }),
    }];
    m.status = DefinitionStatus::Published;
    d.metrics.push(m);
    d
}

/// The rate rows, in order: EUR Jan, EUR Feb, INR Jan, INR Feb.
fn fx_data(k: &Kernel) -> Vec<KOID> {
    let mut rates = Vec::new();
    for (from, r, since, until) in [
        ("EUR", "1.084500", "2026-01-01", Some("2026-02-01")),
        ("EUR", "1.079250", "2026-02-01", None),
        ("INR", "0.012010", "2026-01-01", Some("2026-02-01")),
        ("INR", "0.011980", "2026-02-01", None),
    ] {
        let mut props = vec![
            ("from_currency", text(from)),
            ("to_currency", text("USD")),
            ("rate", text(r)),
            ("effective_from", text(since)),
        ];
        props.push(("effective_to", until.map_or(Value::Null, text)));
        rates.push(put(k, "shop:fx", None, &props, &[]));
    }
    for (price, code, at) in [
        ("100.00", "EUR", "2026-01-05T10:00:00Z"),
        ("40.00", "EUR", "2026-01-06T10:00:00Z"),
        ("200.00", "EUR", "2026-02-10T10:00:00Z"),
        ("10000.00", "INR", "2026-01-07T10:00:00Z"),
        ("2000.00", "INR", "2026-02-08T10:00:00Z"),
    ] {
        put(
            k,
            "shop:sale",
            None,
            &[
                ("price", text(price)),
                ("code", text(code)),
                ("at", text(at)),
            ],
            &[],
        );
    }
    rates
}

#[test]
fn rates_used_by_a_filter_and_a_sum_are_looked_up_once_per_currency_and_day() {
    let k = mk();
    fx_data(&k);
    let d = fx_def();
    let a = run_on(&k, &d, &ask("usd_sales", &["code"]), &Context::default()).unwrap();
    // over 50 USD: EUR 108.45 (Jan) + 215.85 (Feb); INR 120.10 (Jan); 43.38 and 23.96 dropped
    let got: Vec<(String, String)> = table(&a)
        .into_iter()
        .map(|(k, v)| (k, v.trim_end_matches('0').trim_end_matches('.').to_string()))
        .collect();
    assert_eq!(got, pairs(&[("EUR", "324.3"), ("INR", "120.1")]));
    // five rows on five (currency, day) pairs: each rate is found once for the whole query,
    // whether a filter or the sum asked first
    assert_eq!(a.usage.rate_lookups, 5);
    // the four rate rows were read and counted
    assert_eq!(a.usage.rows_read, 5 + 4);
}

/// PR #78 review: the rate table is the authority on which codes exist. A well-formed code no
/// rate row names (ZZZ) is a missing rate that names no amount; a row already in the target
/// currency is its own value, with no rate looked up or listed.
#[test]
fn an_unknown_well_formed_code_is_a_missing_rate_and_the_target_currency_needs_no_rate() {
    let k = mk();
    fx_data(&k);
    let d = fx_def();
    let sale = |price: &str, code: &str| {
        put(
            &k,
            "shop:sale",
            None,
            &[
                ("price", text(price)),
                ("code", text(code)),
                ("at", text("2026-01-09T10:00:00Z")),
            ],
            &[],
        )
    };
    // USD to USD: 70.00 passes the over-50 filter as itself
    sale("70.00", "USD");
    let a = run_on(&k, &d, &ask("usd_sales", &["code"]), &Context::default()).unwrap();
    let usd = a
        .groups
        .iter()
        .find(|g| g.key[0].1 == text("USD"))
        .expect("a USD group");
    assert_eq!(usd.value.to_string().trim_end_matches('0'), "70.");
    assert_eq!(a.usage.rate_lookups, 5, "the USD row looked up no rate");
    assert_eq!(
        a.provenance.rate_rows.len(),
        4,
        "no rate row is listed for USD"
    );

    sale("123.45", "ZZZ");
    let err = run_on(&k, &d, &ask("usd_sales", &[]), &Context::default()).unwrap_err();
    assert_eq!(err.code(), "rate_missing", "{err:?}");
    let shown = format!("{err:?} {:?}", err.findings());
    assert!(!shown.contains("123.45"), "{shown}");
}

// ---- provenance: what an answer was computed from ----

struct Zones;

impl aikoql_kernel::knowledge::metric_eval::TimeZones for Zones {
    fn offset_at(&self, zone: &str, _utc_secs: i64) -> Option<i32> {
        (zone == "UTC").then_some(0)
    }
    fn version(&self) -> &str {
        "2026a-test"
    }
}

fn version_of(k: &Kernel, koid: KOID) -> u64 {
    k.get(Subject::with_roles("root", &["admin"]), &koid)
        .unwrap()
        .version
}

#[test]
fn provenance_names_every_metric_the_ontology_the_snapshot_and_the_zone_database() {
    let k = mk();
    shop_data(&k, None);
    let (d, named) = published(&k, None);
    let ontology = Some(named);
    let zones = Zones;
    let ctx = Context {
        ontology,
        zones: Some(&zones),
        ..Default::default()
    };
    let aov = plan(&d, &ask("aov", &[])).unwrap();
    let a = run(&k, &alice(), None, &d, &aov, &ctx).unwrap();
    let digest = |id: &str| {
        aikoql_kernel::knowledge::governance::policy_digest(
            &d.metrics.iter().find(|m| m.id == id).unwrap().to_value(),
        )
    };
    let p = &a.provenance;
    assert_eq!(
        p.metrics,
        vec![
            ("aov".to_string(), digest("aov")),
            ("order_count".to_string(), digest("order_count")),
            ("revenue".to_string(), digest("revenue")),
        ]
    );
    assert_eq!(p.ontology, ontology);
    assert_eq!(p.tz_database.as_deref(), Some("2026a-test"));
    assert!(p.snapshot > 0);
    assert!(p.rate_rows.is_empty(), "no conversion, no rate rows");
    // without zones there is no zone database to name
    let a = exec(&k, &ask("revenue", &[])).unwrap();
    assert_eq!(a.provenance.tz_database, None);
}

#[test]
fn provenance_lists_each_rate_row_used_even_one_only_a_filter_used() {
    let k = mk();
    let rates = fx_data(&k);
    let d = fx_def();
    let a = run_on(&k, &d, &ask("usd_sales", &["code"]), &Context::default()).unwrap();
    // the Feb INR sale (23.96 USD) is filtered out, yet its rate decided that: it is listed
    let mut want: Vec<(String, KOID, u64)> = rates
        .iter()
        .map(|r| ("FxRate".to_string(), *r, version_of(&k, *r)))
        .collect();
    want.sort();
    assert_eq!(a.provenance.rate_rows, want);
}

#[test]
fn the_same_question_over_the_same_data_has_the_same_provenance_and_a_changed_rate_row_changes_it()
{
    let k = mk();
    let rates = fx_data(&k);
    let d = fx_def();
    let q = ask("usd_sales", &["code"]);
    let one = run_on(&k, &d, &q, &Context::default()).unwrap().provenance;
    let two = run_on(&k, &d, &q, &Context::default()).unwrap().provenance;
    let without_snapshot = |p: &Provenance| Provenance {
        snapshot: 0,
        ..p.clone()
    };
    assert_eq!(without_snapshot(&one), without_snapshot(&two));
    // the EUR January rate is corrected: a new version of that row
    let mut req = RememberRequest::update(
        alice(),
        rates[0],
        Metadata {
            type_name: "shop:fx".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in [
        ("from_currency", text("EUR")),
        ("to_currency", text("USD")),
        ("rate", text("1.084600")),
        ("effective_from", text("2026-01-01")),
        ("effective_to", text("2026-02-01")),
    ] {
        req.properties.insert(key.into(), v);
    }
    k.remember(req).unwrap();
    let three = run_on(&k, &d, &q, &Context::default()).unwrap().provenance;
    assert_ne!(without_snapshot(&three), without_snapshot(&one));
    let eur_jan = |p: &Provenance| {
        p.rate_rows
            .iter()
            .find(|(_, koid, _)| *koid == rates[0])
            .map(|(_, _, v)| *v)
    };
    assert!(eur_jan(&three) > eur_jan(&one));
}

#[test]
fn a_row_outside_the_window_is_never_converted_or_counted_in_the_provenance() {
    let k = mk();
    let rates = fx_data(&k);
    // no rate covers December 2025: converting this row would be an error
    put(
        &k,
        "shop:sale",
        None,
        &[
            ("price", text("70.00")),
            ("code", text("EUR")),
            ("at", text("2025-12-15T10:00:00Z")),
        ],
        &[],
    );
    let d = fx_def();
    let mut q = ask("usd_sales", &["code"]);
    q.time = Some(TimeWindow {
        from: Some("2026-02-01".into()),
        to: Some("2026-03-01".into()),
        grain: None,
    });
    let a = run_on(&k, &d, &q, &Context::default()).unwrap();
    // February only: EUR 215.85; the INR 23.96 is under the 50 USD filter
    let got: Vec<(String, String)> = table(&a)
        .into_iter()
        .map(|(k, v)| (k, v.trim_end_matches('0').trim_end_matches('.').to_string()))
        .collect();
    assert_eq!(got, pairs(&[("EUR", "215.85")]));
    // only the February rates decided the answer
    let mut want: Vec<(String, KOID, u64)> = [rates[1], rates[3]]
        .iter()
        .map(|r| ("FxRate".to_string(), *r, version_of(&k, *r)))
        .collect();
    want.sort();
    assert_eq!(a.provenance.rate_rows, want);
}

#[test]
fn a_derived_metric_holds_its_parts_answers_and_join_targets_until_they_are_combined() {
    let k = mk();
    shop_data(&k, None);
    let bytes = |metric: &str| exec(&k, &ask(metric, &["region"])).unwrap().usage.bytes;
    // while order_count runs, revenue's answer and the customers both read are still held
    assert!(bytes("aov") > bytes("revenue").max(bytes("order_count")));
    // but not the page revenue's index walk reserved (256 KOIDs, over 4 KiB): it ends with the walk
    let kept = bytes("aov") - bytes("order_count");
    assert!(
        kept < 256 * 16,
        "{kept} bytes of revenue's part outlived it"
    );
}

// ---- C6 answerability: one check before any run -------------------------------------------------

fn hide_amount(k: &Kernel) {
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in [
        ("name", text("hide-amount")),
        ("effect", text("deny")),
        ("principal", text("alice")),
        ("action", text("read")),
        ("resource_type", text("shop:order")),
        ("properties", Value::List(vec![text("amount")])),
    ] {
        req.properties.insert(key.into(), v);
    }
    k.remember(req).unwrap();
}

fn findings_of(r: Result<impl std::fmt::Debug, ExecError>) -> Vec<Finding> {
    match r {
        Err(ExecError::Refused(f)) => f,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn answerable_and_query_agree_on_every_question() {
    let questions = [
        ask("revenue", &[]),
        ask("revenue", &["region"]),
        ask("aov", &[]),
        ask("profit", &["planet"]),
        ask("revenue", &["sku"]),
        ask("revenue", &["segment"]),
    ];
    for hidden in [false, true] {
        let k = mk();
        shop_data(&k, None);
        if hidden {
            hide_amount(&k);
        }
        for q in &questions {
            let ctx = Context::default();
            let a = answerable(&k, &alice(), None, &shop_b(), q, &ctx);
            let r = query(&k, &alice(), None, &shop_b(), q, &ctx);
            match (&a, &r) {
                (Ok(p), Ok(_)) => assert_eq!(p, &plan(&shop_b(), q).unwrap()),
                (Err(ExecError::Refused(x)), Err(ExecError::Refused(y))) => assert_eq!(x, y),
                _ => panic!("{q:?} hidden={hidden}: answerable {a:?} but query {r:?}"),
            }
        }
    }
}

#[test]
fn answerable_refuses_a_hidden_column_without_reading_a_row() {
    let k = mk();
    shop_data(&k, None);
    hide_amount(&k);
    let f = findings_of(answerable(
        &k,
        &alice(),
        None,
        &shop_b(),
        &ask("revenue", &[]),
        &Context::default(),
    ));
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].category, Category::SourceInaccessible);
}

#[test]
fn answerable_applies_the_same_tenant_rule_as_run() {
    let k = mk();
    shop_data(&k, Some("acme"));
    let scoped = Subject::in_tenant(alice(), "acme");
    let q = ask("revenue", &[]);
    let ctx = Context::default();
    assert!(matches!(
        answerable(&k, &scoped, Some("globex"), &shop_b(), &q, &ctx),
        Err(ExecError::Invalid(_))
    ));
    assert!(answerable(&k, &scoped, Some("acme"), &shop_b(), &q, &ctx).is_ok());
    assert!(answerable(&k, &scoped, None, &shop_b(), &q, &ctx).is_ok());
}

#[test]
fn a_malformed_question_is_invalid_not_a_category() {
    let k = mk();
    let r = answerable(
        &k,
        &alice(),
        None,
        &shop_b(),
        &ask("", &[]),
        &Context::default(),
    );
    assert!(matches!(r, Err(ExecError::Invalid(_))), "{r:?}");
}

#[test]
fn a_budget_the_question_exceeds_is_evidence_insufficient() {
    let k = mk();
    shop_data(&k, None);
    let ctx = Context {
        limits: Limits {
            max_rows_read: 3,
            ..Limits::default()
        },
        ..Default::default()
    };
    let err = query(&k, &alice(), None, &shop_b(), &ask("revenue", &[]), &ctx).unwrap_err();
    assert!(matches!(err, ExecError::RowsRead { limit: 3 }), "{err:?}");
    let f = err.findings();
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].category, Category::EvidenceInsufficient);
    // every budget is this category; nothing else is
    for e in [
        ExecError::RowsRead { limit: 1 },
        ExecError::GroupRows { limit: 1 },
        ExecError::Groups { limit: 1 },
        ExecError::Bytes { limit: 1 },
        ExecError::Deadline { limit_ms: 1 },
    ] {
        let f = e.findings();
        assert_eq!(f.len(), 1, "{e:?}");
        assert_eq!(f[0].category, Category::EvidenceInsufficient, "{e:?}");
    }
    for e in [ExecError::Invalid("x".into()), ExecError::Unsupported("x")] {
        assert!(e.findings().is_empty(), "{e:?}");
    }
}

#[test]
fn a_mapped_class_with_no_rows_answers_its_on_empty() {
    let k = mk();
    let a = query(
        &k,
        &alice(),
        None,
        &shop_b(),
        &ask("revenue", &[]),
        &Context::default(),
    )
    .unwrap();
    assert_eq!(a.groups.len(), 1, "{:?}", a.groups);
    assert_eq!(a.usage.rows_read, 0);
}

// ---- C7 semi-additive: one row per entity per time bucket ---------------------------------------

/// New York, fixed at EST: enough to show a date is never shifted by a zone.
struct NewYork;

impl aikoql_kernel::knowledge::metric_eval::TimeZones for NewYork {
    fn offset_at(&self, zone: &str, _utc_secs: i64) -> Option<i32> {
        match zone {
            "UTC" => Some(0),
            "America/New_York" => Some(-5 * 3600),
            _ => None,
        }
    }
    fn version(&self) -> &str {
        "2026a-test"
    }
}

fn semi(period: PeriodValue) -> Aggregation {
    Aggregation::SemiAdditive {
        non_additive_over: vec!["time".into()],
        period_value: period,
        entity: SemanticRef::Property {
            class: "Balance".into(),
            property: "account_id".into(),
        },
    }
}

/// Balances of accounts held by customers: `closing` (last in period), `closing_cf` (carried
/// forward) and `deposits` (additive, over the same Date-typed time).
fn balance_def() -> OntologyDef {
    let mut d = shop_b();
    class(
        &mut d,
        "Balance",
        &[
            ("account_id", "Text"),
            ("as_of", "Date"),
            ("balance", "Float"),
        ],
    );
    let b = d.property_defs.get_mut("balance").unwrap();
    b.decimal = Some((18, 2));
    b.currency = Some("USD".into());
    d.insert_relationship(ontology_shop::reference("held_by", "Balance", "Customer"));
    d.mappings.push(mapping(
        "Balance",
        "shop:balance",
        vec![ontology_shop::link(
            "held_by",
            "customer_id",
            "shop:customer",
        )],
    ));
    for (id, aggregation) in [
        ("closing", semi(PeriodValue::LastInPeriod)),
        ("closing_cf", semi(PeriodValue::CarryForward)),
        ("deposits", Aggregation::Additive),
    ] {
        let mut m = metric(
            id,
            agg(AggFunc::Sum, prop("Balance", "balance")),
            aggregation,
        );
        m.grain = vec![SemanticRef::Class("Balance".into())];
        m.dimensions = vec!["region".into()];
        m.time = Some(TimeSemantics {
            time: SemanticRef::Property {
                class: "Balance".into(),
                property: "as_of".into(),
            },
            timezone: "America/New_York".into(),
        });
        m.status = DefinitionStatus::Published;
        d.metrics.push(m);
    }
    d
}

/// Dataset B's balance rows, held by customers in EU (C1, C5) and IN (C3, C6).
fn balance_data(k: &Kernel) {
    let customer = |region: &str| put(k, "shop:customer", None, &[("region", text(region))], &[]);
    let (c1, c3, c5, c6) = (
        customer("EU"),
        customer("IN"),
        customer("EU"),
        customer("IN"),
    );
    for (account, by, as_of, amount) in [
        ("A1", c1, "2026-01-10", "500.00"),
        ("A1", c1, "2026-01-25", "650.00"),
        ("A1", c1, "2026-02-15", "600.00"),
        ("A1", c1, "2026-03-05", "700.00"),
        ("A2", c3, "2026-01-31", "1200.00"),
        ("A2", c3, "2026-02-28", "1100.00"),
        ("A3", c5, "2026-02-01", "50.00"),
        ("A3", c5, "2026-03-31", "75.00"),
        ("A4", c6, "2026-01-15", "10000.00"),
    ] {
        balance(k, Some(account), by, as_of, amount);
    }
}

fn balance(k: &Kernel, account: Option<&str>, by: KOID, as_of: &str, amount: &str) -> KOID {
    put(
        k,
        "shop:balance",
        None,
        &[
            ("account_id", account.map_or(Value::Null, text)),
            ("as_of", text(as_of)),
            ("balance", text(amount)),
        ],
        &[("held_by", by)],
    )
}

fn monthly(metric: &str, group_by: &[&str], window: Option<(&str, &str)>) -> Question {
    let mut q = ask(metric, group_by);
    q.time = Some(TimeWindow {
        from: window.map(|w| w.0.to_string()),
        to: window.map(|w| w.1.to_string()),
        grain: Some("month".into()),
    });
    q
}

fn ny() -> Context<'static> {
    Context {
        zones: Some(&NewYork),
        ..Default::default()
    }
}

fn on_balances(k: &Kernel, d: &OntologyDef, q: &Question) -> Result<Answer, ExecError> {
    query(k, &alice(), None, d, q, &ny())
}

fn sorted(mut t: Vec<(String, String)>) -> Vec<(String, String)> {
    t.sort();
    t
}

#[test]
fn last_in_period_takes_each_account_s_latest_row_in_the_month() {
    let k = mk();
    balance_data(&k);
    let d = balance_def();
    let a = on_balances(&k, &d, &monthly("closing", &[], None)).unwrap();
    // A3's 2026-02-01 is a date: February in any zone, never shifted into January
    assert_eq!(
        table(&a),
        pairs(&[
            ("2026-01-01", "11850.00"),
            ("2026-02-01", "1750.00"),
            ("2026-03-01", "775.00"),
        ])
    );
    assert_eq!(
        a.groups[1].rows, 3,
        "one row per account with a February row"
    );
    let a = on_balances(&k, &d, &monthly("closing", &["region"], None)).unwrap();
    assert_eq!(
        sorted(table(&a)),
        pairs(&[
            ("EU/2026-01-01", "650.00"),
            ("EU/2026-02-01", "650.00"),
            ("EU/2026-03-01", "775.00"),
            ("IN/2026-01-01", "11200.00"),
            ("IN/2026-02-01", "1100.00"),
        ])
    );
}

#[test]
fn carry_forward_takes_each_account_s_latest_row_up_to_the_month_s_end() {
    let k = mk();
    balance_data(&k);
    let d = balance_def();
    let a = on_balances(&k, &d, &monthly("closing_cf", &[], None)).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[
            ("2026-01-01", "11850.00"),
            ("2026-02-01", "11750.00"),
            ("2026-03-01", "11875.00"),
        ])
    );
    assert_eq!(a.usage.rows_read, 9, "a carried row is read once");
    let a = on_balances(&k, &d, &monthly("closing_cf", &["region"], None)).unwrap();
    assert_eq!(
        sorted(table(&a)),
        pairs(&[
            ("EU/2026-01-01", "650.00"),
            ("EU/2026-02-01", "650.00"),
            ("EU/2026-03-01", "775.00"),
            ("IN/2026-01-01", "11200.00"),
            ("IN/2026-02-01", "11100.00"),
            ("IN/2026-03-01", "11100.00"),
        ])
    );
}

#[test]
fn a_window_picks_buckets_and_still_carries_balances_set_before_it() {
    let k = mk();
    balance_data(&k);
    let d = balance_def();
    let feb = Some(("2026-02-01", "2026-03-01"));
    let a = on_balances(&k, &d, &monthly("closing_cf", &[], feb)).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("2026-02-01", "11750.00")]),
        "A4 is carried"
    );
    let a = on_balances(&k, &d, &monthly("closing", &[], feb)).unwrap();
    assert_eq!(table(&a), pairs(&[("2026-02-01", "1750.00")]));
}

#[test]
fn a_window_that_cuts_a_bucket_or_names_an_instant_is_unsupported() {
    let d = balance_def();
    for w in [
        ("2026-02-15", "2026-03-01"),
        ("2026-02-01", "2026-03-10"),
        ("2026-02-01T00:00:00Z", "2026-03-01T00:00:00Z"),
    ] {
        let r = plan(&d, &monthly("closing_cf", &[], Some(w)));
        match r {
            Err(PlanError::Unanswerable(f)) => assert!(
                f.iter()
                    .any(|f| f.category == Category::TimeRangeUnsupported),
                "{w:?}: {f:?}"
            ),
            other => panic!("{w:?}: {other:?}"),
        }
    }
    assert!(plan(
        &d,
        &monthly("closing_cf", &[], Some(("2026-01-01", "2026-04-01")))
    )
    .is_ok());
}

#[test]
fn a_date_has_no_hours() {
    let d = balance_def();
    for metric in ["closing", "deposits"] {
        let mut q = ask(metric, &[]);
        q.time = Some(TimeWindow {
            grain: Some("hour".into()),
            ..Default::default()
        });
        match plan(&d, &q) {
            Err(PlanError::Unanswerable(f)) => {
                assert!(
                    f.iter()
                        .any(|f| f.category == Category::TimeRangeUnsupported),
                    "{f:?}"
                )
            }
            other => panic!("{metric}: {other:?}"),
        }
    }
}

#[test]
fn an_additive_metric_buckets_a_date_without_shifting_it() {
    let k = mk();
    balance_data(&k);
    let a = on_balances(&k, &balance_def(), &monthly("deposits", &[], None)).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[
            ("2026-01-01", "12350.00"),
            ("2026-02-01", "1750.00"),
            ("2026-03-01", "775.00"),
        ])
    );
}

#[test]
fn an_account_counts_where_its_picked_row_puts_it() {
    let k = mk();
    let eu = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    let inr = put(&k, "shop:customer", None, &[("region", text("IN"))], &[]);
    balance(&k, Some("A5"), eu, "2026-01-05", "100.00");
    balance(&k, Some("A5"), inr, "2026-01-25", "300.00");
    balance(&k, Some("A6"), eu, "2026-01-07", "40.00");
    let d = balance_def();
    let a = on_balances(&k, &d, &monthly("closing", &["region"], None)).unwrap();
    assert_eq!(
        sorted(table(&a)),
        pairs(&[("EU/2026-01-01", "40.00"), ("IN/2026-01-01", "300.00")]),
        "A5 moved to IN: its stale EU row never counts"
    );
    // the question's filter applies to the picked row, not before the pick
    let mut q = monthly("closing", &[], None);
    q.filters = vec![QuestionFilter {
        dimension: "region".into(),
        op: FilterOp::Eq,
        value: Literal::Text("EU".into()),
    }];
    let a = on_balances(&k, &d, &q).unwrap();
    assert_eq!(table(&a), pairs(&[("2026-01-01", "40.00")]));
}

#[test]
fn two_rows_on_an_account_s_latest_date_are_an_error_naming_no_value() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    // an earlier tie the later row supersedes is no error
    balance(&k, Some("A8"), c, "2026-01-05", "1.00");
    balance(&k, Some("A8"), c, "2026-01-05", "2.00");
    balance(&k, Some("A8"), c, "2026-01-20", "3.00");
    let d = balance_def();
    let a = on_balances(&k, &d, &monthly("closing", &[], None)).unwrap();
    assert_eq!(table(&a), pairs(&[("2026-01-01", "3.00")]));

    balance(&k, Some("A9"), c, "2026-01-20", "10.00");
    balance(&k, Some("A9"), c, "2026-01-20", "20.00");
    for metric in ["closing", "closing_cf"] {
        let err = on_balances(&k, &d, &monthly(metric, &[], None)).unwrap_err();
        match &err {
            ExecError::SemiAdditiveTie { at } => assert_eq!(at, "Balance.as_of"),
            other => panic!("{metric}: {other:?}"),
        }
        let shown = format!("{err:?}");
        assert!(!shown.contains("10.00") && !shown.contains("A9"), "{shown}");
    }
}

#[test]
fn two_instants_on_one_day_are_ordered_by_the_instant_and_only_the_same_instant_ties() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    let d = balance_def_at_instants();
    // inserted latest-first, so the pick cannot ride on load order
    balance(&k, Some("A1"), c, "2026-02-10T10:00:00Z", "20.00");
    balance(&k, Some("A1"), c, "2026-02-10T09:00:00Z", "10.00");
    balance(&k, Some("A2"), c, "2026-02-11T09:00:00.000000002Z", "7.00");
    balance(&k, Some("A2"), c, "2026-02-11T09:00:00.000000001Z", "5.00");
    for metric in ["closing", "closing_cf"] {
        let a = on_balances(&k, &d, &monthly(metric, &[], None)).unwrap();
        assert_eq!(table(&a), pairs(&[("2026-02-01", "27.00")]), "{metric}");
    }
    balance(&k, Some("A3"), c, "2026-02-12T08:00:00Z", "1.00");
    balance(&k, Some("A3"), c, "2026-02-12T08:00:00Z", "2.00");
    let err = on_balances(&k, &d, &monthly("closing", &[], None)).unwrap_err();
    assert!(
        matches!(&err, ExecError::SemiAdditiveTie { at } if at == "Balance.as_of"),
        "{err:?}"
    );
}

#[test]
fn a_row_with_no_entity_is_an_error() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    balance(&k, None, c, "2026-01-05", "1.00");
    let err = on_balances(&k, &balance_def(), &monthly("closing", &[], None)).unwrap_err();
    match err {
        ExecError::SemiAdditiveEntity { at } => assert_eq!(at, "Balance.account_id"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_hidden_entity_column_refuses_before_any_read() {
    let k = mk();
    balance_data(&k);
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        Metadata {
            type_name: "aikoql:policy".into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in [
        ("name", text("hide-account")),
        ("effect", text("deny")),
        ("principal", text("alice")),
        ("action", text("read")),
        ("resource_type", text("shop:balance")),
        ("properties", Value::List(vec![text("account_id")])),
    ] {
        req.properties.insert(key.into(), v);
    }
    k.remember(req).unwrap();
    let f = findings_of(on_balances(
        &k,
        &balance_def(),
        &monthly("closing", &[], None),
    ));
    assert_eq!(f[0].category, Category::SourceInaccessible, "{f:?}");
}

#[test]
fn what_semi_additive_cannot_yet_evaluate_is_unsupported_on_both_paths() {
    let k = mk();
    balance_data(&k);
    // over a dimension rather than time
    let mut over_region = balance_def();
    let i = over_region
        .metrics
        .iter()
        .position(|m| m.id == "closing")
        .unwrap();
    if let Some(Aggregation::SemiAdditive {
        non_additive_over, ..
    }) = &mut over_region.metrics[i].aggregation
    {
        *non_additive_over = vec!["region".into()];
    }
    // a derived metric over a semi-additive part
    let mut derived = balance_def();
    let mut ratio = metric(
        "carried_share",
        MetricExpr::Arith {
            op: aikoql_kernel::knowledge::metric::ArithOp::Div,
            left: Box::new(MetricExpr::Metric("closing".into())),
            right: Box::new(MetricExpr::Metric("closing_cf".into())),
        },
        Aggregation::Derived,
    );
    ratio.grain = vec![SemanticRef::Class("Balance".into())];
    ratio.dimensions = vec!["region".into()];
    ratio.time = derived.metrics[i].time.clone();
    ratio.status = DefinitionStatus::Published;
    derived.metrics.push(ratio);
    // a currency conversion inside a semi-additive metric: the rate date of a carried row is
    // not decided
    let mut converted = fx_def();
    let s = converted
        .metrics
        .iter()
        .position(|m| m.id == "usd_sales")
        .unwrap();
    converted.metrics[s].aggregation = Some(Aggregation::SemiAdditive {
        non_additive_over: vec!["time".into()],
        period_value: PeriodValue::LastInPeriod,
        entity: SemanticRef::Property {
            class: "Sale".into(),
            property: "code".into(),
        },
    });
    for (d, metric) in [
        (&over_region, "closing"),
        (&derived, "carried_share"),
        (&converted, "usd_sales"),
    ] {
        let q = monthly(metric, &[], None);
        let a = answerable(&k, &alice(), None, d, &q, &ny());
        assert!(
            matches!(a, Err(ExecError::Unsupported(_))),
            "{metric}: {a:?}"
        );
        let p = plan(d, &q).unwrap();
        let r = run(&k, &alice(), None, d, &p, &ny());
        assert!(
            matches!(r, Err(ExecError::Unsupported(_))),
            "{metric}: {r:?}"
        );
    }
}

#[test]
fn a_plan_made_before_the_period_value_changed_is_invalid() {
    let k = mk();
    balance_data(&k);
    let d = balance_def();
    let p = plan(&d, &monthly("closing", &[], None)).unwrap();
    let mut changed = d.clone();
    let i = changed
        .metrics
        .iter()
        .position(|m| m.id == "closing")
        .unwrap();
    changed.metrics[i].aggregation = Some(semi(PeriodValue::CarryForward));
    let r = run(&k, &alice(), None, &changed, &p, &ny());
    assert!(matches!(r, Err(ExecError::Invalid(_))), "{r:?}");
    let mut moved = d.clone();
    if let Some(Aggregation::SemiAdditive { entity, .. }) = &mut moved.metrics[i].aggregation {
        *entity = SemanticRef::Property {
            class: "Balance".into(),
            property: "balance".into(),
        };
    }
    let r = run(&k, &alice(), None, &moved, &p, &ny());
    assert!(matches!(r, Err(ExecError::Invalid(_))), "{r:?}");
}

#[test]
fn answerable_and_query_agree_on_semi_additive_questions() {
    let k = mk();
    balance_data(&k);
    let d = balance_def();
    let mut ungrouped = ask("closing", &[]);
    ungrouped.time = None;
    for q in [
        monthly("closing", &[], None),
        monthly("closing_cf", &["region"], None),
        ungrouped,
        monthly("closing_cf", &[], Some(("2026-02-15", "2026-03-01"))),
    ] {
        let a = answerable(&k, &alice(), None, &d, &q, &ny());
        let r = on_balances(&k, &d, &q);
        match (&a, &r) {
            (Ok(_), Ok(_)) => {}
            (Err(ExecError::Refused(x)), Err(ExecError::Refused(y))) => assert_eq!(x, y),
            _ => panic!("{q:?}: answerable {a:?} but query {r:?}"),
        }
    }
}

#[test]
fn a_window_on_a_date_timed_metric_keeps_its_first_day() {
    let k = mk();
    balance_data(&k);
    let feb = Some(("2026-02-01", "2026-03-01"));
    let a = on_balances(&k, &balance_def(), &monthly("deposits", &[], feb)).unwrap();
    // A3's 2026-02-01 row is inside February's window; A2's 2026-02-28 too
    assert_eq!(table(&a), pairs(&[("2026-02-01", "1750.00")]));
    assert_eq!(a.groups[0].rows, 3);
}

// ---- C7 review: carry past the last row; parity for hour and instant windows --------------------

#[test]
fn carry_forward_reaches_a_window_after_the_last_row() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    balance(&k, Some("A1"), c, "2026-01-15", "500.00");
    let d = balance_def();
    let march = Some(("2026-03-01", "2026-04-01"));
    let a = on_balances(&k, &d, &monthly("closing_cf", &[], march)).unwrap();
    assert_eq!(table(&a), pairs(&[("2026-03-01", "500.00")]));
    let q = monthly("closing_cf", &[], Some(("2026-02-01", "2026-04-01")));
    let a = on_balances(&k, &d, &q).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("2026-02-01", "500.00"), ("2026-03-01", "500.00")])
    );
    // last in period carries nothing into a month with no row
    let a = on_balances(&k, &d, &monthly("closing", &[], march)).unwrap();
    assert!(a.groups.is_empty(), "{:?}", a.groups);
}

/// The balance metrics timed by an instant instead of a date.
fn balance_def_at_instants() -> OntologyDef {
    let mut d = balance_def();
    d.property_defs.get_mut("as_of").unwrap().value_type = "DateTime".into();
    d
}

#[test]
fn hour_buckets_and_instant_windows_are_refused_where_they_cannot_run() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    balance(&k, Some("A1"), c, "2026-01-15", "500.00");
    let hourly = |metric: &str| {
        let mut q = ask(metric, &[]);
        q.time = Some(TimeWindow {
            grain: Some("hour".into()),
            ..Default::default()
        });
        q
    };
    let instants = |metric: &str| {
        let mut q = ask(metric, &[]);
        q.time = Some(TimeWindow {
            from: Some("2026-01-01T00:00:00Z".into()),
            to: Some("2026-02-01T00:00:00Z".into()),
            grain: None,
        });
        q
    };
    let cases = [
        // a semi-additive metric picks per day bucket or coarser
        (balance_def_at_instants(), hourly("closing")),
        // a date-timed metric is windowed by dates
        (balance_def(), instants("deposits")),
    ];
    for (d, q) in cases {
        let a = answerable(&k, &alice(), None, &d, &q, &ny());
        match &a {
            Err(ExecError::Refused(f)) => assert!(
                f.iter()
                    .any(|f| f.category == Category::TimeRangeUnsupported),
                "{q:?}: {f:?}"
            ),
            other => panic!("{q:?}: {other:?}"),
        }
        let r = on_balances(&k, &d, &q);
        assert!(matches!(r, Err(ExecError::Refused(_))), "{q:?}: {r:?}");
    }
}

// ---- C8: every failure has a stable code the surfaces return ------------------------------------

#[test]
fn every_failure_has_a_stable_code() {
    use aikoql_kernel::knowledge::metric_eval::EvalError;
    for (e, code) in [
        (ExecError::Refused(vec![]), "unanswerable"),
        (ExecError::RowsRead { limit: 1 }, "evidence_insufficient"),
        (ExecError::GroupRows { limit: 1 }, "evidence_insufficient"),
        (ExecError::Groups { limit: 1 }, "evidence_insufficient"),
        (ExecError::Bytes { limit: 1 }, "evidence_insufficient"),
        (ExecError::Deadline { limit_ms: 1 }, "evidence_insufficient"),
        (ExecError::IndexEntries, "scan_limit"),
        (ExecError::Unsupported("x"), "unsupported"),
        (ExecError::Invalid("x".into()), "invalid_question"),
        (
            ExecError::SemiAdditiveTie { at: "B.t".into() },
            "semi_additive_tie",
        ),
        (
            ExecError::SemiAdditiveEntity { at: "B.e".into() },
            "semi_additive_entity_missing",
        ),
        (
            ExecError::ManyEdges {
                class: "A".into(),
                relationship: "r".into(),
            },
            "fan_out",
        ),
        (ExecError::Eval(EvalError::Overflow), "overflow"),
        (
            ExecError::Eval(EvalError::DistinctBudget),
            "evidence_insufficient",
        ),
        (
            ExecError::Eval(EvalError::UnknownZone("Mars/Base".into())),
            "unknown_time_zone",
        ),
    ] {
        assert_eq!(e.code(), code, "{e:?}");
    }
    // from real rows: a missing code, an invalid code and a date before the first rate
    let failing = |code: Value, at: &str| {
        let k = mk();
        fx_data(&k);
        put(
            &k,
            "shop:sale",
            None,
            &[("price", text("75.00")), ("code", code), ("at", text(at))],
            &[],
        );
        run_on(&k, &fx_def(), &ask("usd_sales", &[]), &Context::default()).unwrap_err()
    };
    assert_eq!(
        failing(Value::Null, "2026-01-09T10:00:00Z").code(),
        "currency_code_missing"
    );
    assert_eq!(
        failing(text("<script>eu"), "2026-01-09T10:00:00Z").code(),
        "currency_code_invalid"
    );
    assert_eq!(
        failing(text("EUR"), "2025-12-31T10:00:00Z").code(),
        "rate_missing"
    );
}

/// Count distinct past its memory budget is a budget like the others: the question needed more
/// than it allows, so it is refused as evidence_insufficient, never failed.
#[test]
fn a_distinct_budget_is_evidence_insufficient_like_every_budget() {
    use aikoql_kernel::knowledge::metric_eval::EvalError;
    let e = ExecError::Eval(EvalError::DistinctBudget);
    assert_eq!(e.code(), "evidence_insufficient");
    let f = e.findings();
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].category, Category::EvidenceInsufficient);
    assert!(f[0].message.contains("memory"), "{f:?}");
}

// ---- C10 (Dataset B): groups in value order; a group's rows are the rows that gave a value ----

/// shop_b with an Int `tier` on the customer, a dimension of revenue.
fn tiered() -> OntologyDef {
    let mut d = shop_b();
    class(
        &mut d,
        "Customer",
        &[("region", "Text"), ("segment", "Text"), ("tier", "Int")],
    );
    d.dimensions.push(dimension("tier", "Customer", "tier"));
    d.metrics[0].dimensions.push("tier".into());
    d
}

#[test]
fn groups_come_in_value_order_with_nulls_last() {
    let k = mk();
    for (region, tier) in [("EU", 256), ("APAC", -1), ("IN", 2)] {
        let c = put(
            &k,
            "shop:customer",
            None,
            &[("region", text(region)), ("tier", Value::Int(tier))],
            &[],
        );
        put(
            &k,
            "shop:order",
            None,
            &[
                ("amount", text("10.00")),
                ("status", text("paid")),
                ("placed_at", text("2026-01-10T12:00:00Z")),
            ],
            &[("placed_by", c)],
        );
    }
    put(
        &k,
        "shop:order",
        None,
        &[("amount", text("1.00")), ("status", text("paid"))],
        &[],
    );
    let d = tiered();
    let keys = |dim: &str| -> Vec<String> {
        let a = run_on(&k, &d, &ask("revenue", &[dim]), &Context::default()).unwrap();
        table(&a).into_iter().map(|(key, _)| key).collect()
    };
    // text by its characters, never by its length first
    assert_eq!(keys("region"), ["APAC", "EU", "IN", "null"]);
    // a number by its value: -1 before 2 before 256
    assert_eq!(keys("tier"), ["Int(-1)", "Int(2)", "Int(256)", "null"]);
}

#[test]
fn a_groups_rows_are_the_rows_that_gave_a_value_and_a_group_of_nulls_is_still_listed() {
    let k = mk();
    let eu = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    let india = put(&k, "shop:customer", None, &[("region", text("IN"))], &[]);
    for (amount, by) in [
        (text("100.00"), eu),
        (Value::Null, eu),
        (Value::Null, india),
    ] {
        put(
            &k,
            "shop:order",
            None,
            &[
                ("amount", amount),
                ("status", text("paid")),
                ("placed_at", text("2026-01-10T12:00:00Z")),
            ],
            &[("placed_by", by)],
        );
    }
    let rows = |metric: &str| -> Vec<(String, usize)> {
        let a = exec(&k, &ask(metric, &["region"])).unwrap();
        a.groups
            .iter()
            .map(|g| (format!("{:?}", g.key[0].1), g.rows))
            .collect()
    };
    let (eu_key, in_key) = (format!("{:?}", text("EU")), format!("{:?}", text("IN")));
    // SUM skips a null amount: it is not a row of the sum ...
    assert_eq!(rows("revenue"), [(eu_key.clone(), 1), (in_key.clone(), 0)]);
    // ... while COUNT counts every order that passed
    assert_eq!(rows("order_count"), [(eu_key, 2), (in_key, 1)]);
    let all = exec(&k, &ask("revenue", &[])).unwrap();
    assert_eq!(all.groups[0].rows, 1);
    // a group whose only values are null sums to null, as in SQL: on_empty decides only a
    // group with no facts
    let a = exec(&k, &ask("revenue", &["region"])).unwrap();
    assert_eq!(table(&a), pairs(&[("EU", "100.00"), ("IN", "null")]));
}

/// Review (Codex, merged range): an edge into another tenant's object is not followed and not
/// charged. Only rows the caller is shown count against the rows-read budget, joined rows
/// included, so the answer at a limit is the same whatever the edge points at.
#[test]
fn an_edge_into_another_tenant_is_not_charged_to_the_rows_read_budget() {
    let k = mk();
    let globex = put(
        &k,
        "shop:customer",
        Some("globex"),
        &[("region", text("GLOBEX"))],
        &[],
    );
    let acme = put(
        &k,
        "shop:customer",
        Some("acme"),
        &[("region", text("EU"))],
        &[],
    );
    let order = |by: KOID| {
        put(
            &k,
            "shop:order",
            Some("acme"),
            &[
                ("amount", text("10.00")),
                ("status", text("paid")),
                ("placed_at", text("2026-01-10T12:00:00Z")),
            ],
            &[("placed_by", by)],
        )
    };
    order(acme);
    order(globex);
    let root = Subject::with_roles("root", &["admin"]);
    let at = |n: usize| {
        run(
            &k,
            &root,
            Some("acme"),
            &shop_b(),
            &planned(&ask("revenue", &["region"])),
            &Context {
                limits: Limits {
                    max_rows_read: n,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    };
    // shown: two acme orders and one acme customer; the globex customer is neither read into
    // the answer nor charged
    let a = at(3).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(table(&a), pairs(&[("EU", "10.00"), ("null", "10.00")]));
    assert!(matches!(at(2), Err(ExecError::RowsRead { .. })));
}

// ---- PR 11 review: the type index is read page by page, under a server cap ----------------------

/// What a query read of the type index: whole-index scans, entries handed out by pages, and the
/// largest page asked for.
#[derive(Default)]
struct IndexReads {
    whole: std::sync::atomic::AtomicU64,
    /// Entries handed out by whole-prefix scans.
    scanned: std::sync::atomic::AtomicU64,
    entries: std::sync::atomic::AtomicU64,
    widest: std::sync::atomic::AtomicU64,
}

impl IndexReads {
    fn now(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::SeqCst;
        (
            self.whole.load(SeqCst),
            self.entries.load(SeqCst),
            self.widest.load(SeqCst),
        )
    }
}

/// Whether `prefix` reads a type index: the global one (`repository.rs`'s `P_TYPE`) or a
/// tenant's (`P_TTYPE`).
fn type_index(prefix: &[u8]) -> bool {
    prefix.starts_with(b"type/") || prefix.starts_with(b"ttype/")
}

/// A memory engine that counts how the type index is read.
struct CountingIndex {
    inner: MemoryEngine,
    reads: Arc<IndexReads>,
}

impl StorageEngine for CountingIndex {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let rows = self.inner.scan(prefix)?;
        if type_index(prefix) {
            use std::sync::atomic::Ordering::SeqCst;
            self.reads.whole.fetch_add(1, SeqCst);
            self.reads.scanned.fetch_add(rows.len() as u64, SeqCst);
        }
        Ok(rows)
    }
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        if type_index(prefix) {
            self.reads
                .whole
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.scan_from(prefix, start)
    }
    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.inner.predecessor(prefix, at)
    }
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        let page = self.inner.scan_page(prefix, after, limit)?;
        if type_index(prefix) {
            use std::sync::atomic::Ordering::SeqCst;
            self.reads.entries.fetch_add(page.len() as u64, SeqCst);
            self.reads.widest.fetch_max(limit as u64, SeqCst);
        }
        Ok(page)
    }
    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        self.inner.write_batch(batch)
    }
}

fn counted() -> (Kernel, Arc<IndexReads>) {
    let reads = Arc::new(IndexReads::default());
    let engine = CountingIndex {
        inner: MemoryEngine::new(),
        reads: reads.clone(),
    };
    let clock = Arc::new(ManualClock::new(10_000));
    (
        Kernel::open(Arc::new(engine), clock, 0xC0FFEE).unwrap(),
        reads,
    )
}

/// Orders of another tenant crowding the type index the caller's few orders share.
const CROWD: usize = 3_000;

/// acme's shop data among `n` globex orders.
fn crowded_by(n: usize) -> (Kernel, Arc<IndexReads>) {
    crowded_in("globex", n)
}

/// acme's shop data and `n` more orders of `tenant` (acme's own, or another tenant's).
fn crowded_in(tenant: &str, n: usize) -> (Kernel, Arc<IndexReads>) {
    let (k, reads) = counted();
    shop_data(&k, Some("acme"));
    for i in 0..n {
        put(
            &k,
            "shop:order",
            Some(tenant),
            &[
                ("amount", text("1.00")),
                ("status", text("paid")),
                (
                    "placed_at",
                    text(&format!("2026-01-{:02}T00:00:00Z", 1 + i % 28)),
                ),
            ],
            &[],
        );
    }
    (k, reads)
}

fn acme_revenue(k: &Kernel, group_by: &[&str], ctx: &Context) -> Result<Answer, ExecError> {
    run(
        k,
        &alice().in_tenant("acme"),
        Some("acme"),
        &shop_b(),
        &planned(&ask("revenue", group_by)),
        ctx,
    )
}

/// The type index's size, every tenant's entries included (read after the query under test).
fn index_size(k: &Kernel, ty: &str) -> u64 {
    k.type_koids(ty).unwrap().len() as u64
}

#[test]
fn another_tenant_s_index_entries_are_never_examined() {
    // a crowd smaller than a page, and one of many pages
    for crowd in [50, CROWD] {
        a_crowd_is_never_examined(crowd);
    }
}

fn a_crowd_is_never_examined(crowd: usize) {
    let (k, reads) = crowded_by(crowd);
    for group_by in [&[][..], &["region"][..]] {
        let (whole, entries, _) = reads.now();
        let a = acme_revenue(&k, group_by, &Context::default()).unwrap();
        let (whole2, entries2, widest) = reads.now();
        assert_eq!(whole2 - whole, 0, "a type index was read whole");
        assert!(widest <= 256, "a page of {widest} entries");
        // acme's four orders are examined, and none of globex's
        assert_eq!(
            entries2 - entries,
            4,
            "another tenant's entries were examined"
        );
        // the answer and the usage are the ones a store without the crowd gives
        let plain = mk();
        shop_data(&plain, Some("acme"));
        let p = acme_revenue(&plain, group_by, &Context::default()).unwrap();
        assert_eq!(table(&a), table(&p));
        assert_eq!(
            a.usage, p.usage,
            "the usage moved with another tenant's entries"
        );
    }
    assert_eq!(index_size(&k, "shop:order"), (crowd + 4) as u64);
}

#[test]
fn the_index_cap_counts_only_the_caller_s_entries() {
    let capped = |cap: usize| Context {
        limits: Limits {
            max_index_entries: cap,
            ..Default::default()
        },
        ..Default::default()
    };
    for crowd in [0, CROWD] {
        let (k, reads) = crowded_by(crowd);
        let (whole, entries, _) = reads.now();
        let e = acme_revenue(&k, &[], &capped(3)).unwrap_err();
        let (whole2, entries2, _) = reads.now();
        assert!(matches!(e, ExecError::IndexEntries), "{e:?}");
        assert_eq!(whole2 - whole, 0, "a type index was read whole");
        assert!(
            entries2 - entries <= 4,
            "{} entries examined",
            entries2 - entries
        );
        // the refusal names no count and no tenant, and claims nothing of the caller's evidence
        assert_eq!(e.code(), "scan_limit");
        assert!(e.findings().is_empty());
        let said = format!("{e:?} {}", e.code());
        assert!(!said.chars().any(|c| c.is_ascii_digit()), "{said}");
        assert!(!said.contains("globex") && !said.contains("acme"), "{said}");
        // acme's own four entries are the whole cost, whatever globex holds
        assert!(acme_revenue(&k, &[], &capped(4)).is_ok(), "crowd {crowd}");
    }
}

#[test]
fn a_question_cannot_lower_the_index_cap() {
    let server = Limits {
        max_index_entries: 1_000,
        ..Default::default()
    };
    for asked in [1, 999, 1_000, usize::MAX] {
        let asked = Limits {
            max_index_entries: asked,
            ..Default::default()
        };
        assert_eq!(server.lower(&asked).max_index_entries, 1_000);
    }
}

#[test]
fn the_deadline_is_checked_before_each_index_page() {
    // acme's own crowd: its walk has many pages
    let (k, reads) = crowded_in("acme", CROWD);
    // past the deadline at once: no page may be read
    let clock = Jump {
        calls: Default::default(),
        jump: 1,
    };
    let ctx = Context {
        limits: Limits {
            deadline_ms: Some(0),
            ..Default::default()
        },
        clock: Some(&clock),
        ..Default::default()
    };
    let (_, entries, _) = reads.now();
    assert!(matches!(
        acme_revenue(&k, &[], &ctx),
        Err(ExecError::Deadline { limit_ms: 0 })
    ));
    assert_eq!(
        reads.now().1 - entries,
        0,
        "a page was read past the deadline"
    );
}

/// A lookup a query makes before its rows (the scope's ontology) walks a type index under the
/// same budget: no page past the deadline, only the scope's own entries walked and counted
/// against the cap, and the deadline and cap left handed on to the rows.
#[test]
fn an_index_budget_pages_under_the_deadline_and_cap_and_hands_on_the_rest() {
    let (k, reads) = crowded_by(300);
    let root = Subject::with_roles("root", &["admin"]);
    let s = k.snapshot_now();
    let n = index_size(&k, "shop:order") as usize;
    let jump = Jump {
        calls: Default::default(),
        jump: 1,
    };
    let late = Limits {
        deadline_ms: Some(0),
        ..Default::default()
    };
    let mut b = IndexBudget::start(&late, Some(&jump));
    let (_, entries, _) = reads.now();
    assert!(matches!(
        b.scan_at(&k, &root, "shop:order", Some("acme"), s),
        Err(ExecError::Deadline { limit_ms: 0 })
    ));
    assert_eq!(
        reads.now().1 - entries,
        0,
        "a page was read past the deadline"
    );
    let clock = ManualClock::new(0);
    let room = Limits {
        deadline_ms: Some(100),
        max_index_entries: n + 5,
        ..Default::default()
    };
    let mut b = IndexBudget::start(&room, Some(&clock));
    let got = b.scan_at(&k, &root, "shop:order", Some("acme"), s).unwrap();
    assert_eq!(got.len(), 4, "acme's four orders, none of globex's");
    assert!(got
        .iter()
        .all(|o| o.metadata.tenant.as_deref() == Some("acme")));
    clock.tick(30);
    let rest = b.rest();
    assert_eq!(
        rest.max_index_entries,
        n + 1,
        "acme's four entries are spent, none of globex's"
    );
    assert_eq!(rest.deadline_ms, Some(70), "the time taken is spent");
    let tight = Limits {
        max_index_entries: 3,
        ..Default::default()
    };
    let mut b = IndexBudget::start(&tight, None);
    assert!(matches!(
        b.scan_at(&k, &root, "shop:order", Some("acme"), s),
        Err(ExecError::IndexEntries)
    ));
}

/// A clock one millisecond further on at every read.
struct Step(std::sync::atomic::AtomicU64);

impl Clock for Step {
    fn millis(&self) -> u64 {
        1_000 + self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }
}

#[test]
fn a_low_deadline_stops_the_index_walk_part_way() {
    // acme's own crowd: another tenant's entries are never walked, so they cannot stand in
    let (k, reads) = crowded_in("acme", CROWD);
    let clock = Step(Default::default());
    let ctx = Context {
        limits: Limits {
            deadline_ms: Some(4),
            ..Default::default()
        },
        clock: Some(&clock),
        ..Default::default()
    };
    let (_, entries, _) = reads.now();
    assert!(matches!(
        acme_revenue(&k, &[], &ctx),
        Err(ExecError::Deadline { limit_ms: 4 })
    ));
    let read = reads.now().1 - entries;
    assert!(
        read < (CROWD / 2) as u64,
        "{read} entries read under a 4 ms deadline"
    );
}

#[test]
fn rate_tables_and_semi_additive_scans_page_the_index_too() {
    // rates: the rate table is read by pages and is under the cap
    let (k, reads) = counted();
    fx_data(&k);
    let plain = mk();
    fx_data(&plain);
    let d = fx_def();
    let q = ask("usd_sales", &["code"]);
    let (whole, _, _) = reads.now();
    let a = run_on(&k, &d, &q, &Context::default()).unwrap();
    assert_eq!(reads.now().0 - whole, 0, "a whole type index was read");
    assert_eq!(
        table(&a),
        table(&run_on(&plain, &d, &q, &Context::default()).unwrap())
    );
    // four rate rows and five sales: a cap of four stops the rates or the sales
    let cap = |n: usize| Context {
        limits: Limits {
            max_index_entries: n,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(matches!(
        run_on(&k, &d, &q, &cap(3)),
        Err(ExecError::IndexEntries)
    ));
    assert!(run_on(&k, &d, &q, &cap(9)).is_ok());
    assert!(matches!(
        run_on(&k, &d, &q, &cap(8)),
        Err(ExecError::IndexEntries)
    ));

    // semi-additive: the balance rows are read by pages and are under the cap
    let (k, reads) = counted();
    balance_data(&k);
    let plain = mk();
    balance_data(&plain);
    let d = balance_def();
    let q = monthly("closing", &[], None);
    let (whole, _, _) = reads.now();
    let a = on_balances(&k, &d, &q).unwrap();
    assert_eq!(reads.now().0 - whole, 0, "a whole type index was read");
    assert_eq!(table(&a), table(&on_balances(&plain, &d, &q).unwrap()));
    let capped = |n: usize| Context {
        limits: Limits {
            max_index_entries: n,
            ..Default::default()
        },
        ..ny()
    };
    assert!(query(&k, &alice(), None, &d, &q, &capped(9)).is_ok());
    assert!(matches!(
        query(&k, &alice(), None, &d, &q, &capped(8)),
        Err(ExecError::IndexEntries)
    ));
}

// ---- PR 11 wave 3: a tenant-scoped type index ---------------------------------------------------

/// The tenant type-index key prefix and its backfill marker (`repository.rs`).
const TENANT_INDEX: &[u8] = b"ttype/";
const TENANT_INDEX_MARKER: &[u8] = b"meta/tenant_type_index";

/// A shared engine that records the prefixes of its predecessor walks (object reads at a
/// snapshot) and, once armed, fails every tenant-index write after the first `allow`.
struct Spy {
    inner: Arc<dyn StorageEngine>,
    walks: std::sync::Mutex<Vec<Vec<u8>>>,
    allow: std::sync::atomic::AtomicI64,
}

impl Spy {
    fn over(inner: Arc<dyn StorageEngine>, allow: i64) -> Arc<Spy> {
        Arc::new(Spy {
            inner,
            walks: Default::default(),
            allow: std::sync::atomic::AtomicI64::new(allow),
        })
    }
    /// Object reads that named `koid`.
    fn reads_of(&self, koid: &KOID) -> usize {
        let id = koid.as_bytes();
        self.walks
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.windows(id.len()).any(|w| w == id))
            .count()
    }
}

impl StorageEngine for Spy {
    fn get(&self, key: &[u8]) -> KResult<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn scan(&self, prefix: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan(prefix)
    }
    fn scan_from(&self, prefix: &[u8], start: &[u8]) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_from(prefix, start)
    }
    fn predecessor(&self, prefix: &[u8], at: &[u8]) -> KResult<Option<(Vec<u8>, Vec<u8>)>> {
        self.walks.lock().unwrap().push(prefix.to_vec());
        self.inner.predecessor(prefix, at)
    }
    fn scan_page(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> KResult<Vec<(Vec<u8>, Vec<u8>)>> {
        self.inner.scan_page(prefix, after, limit)
    }
    fn write_batch(&self, batch: &WriteBatch) -> KResult<()> {
        if batch.puts.iter().any(|(k, _)| k.starts_with(TENANT_INDEX))
            && self.allow.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) <= 0
        {
            return Err(KError::Store("killed mid-backfill".into()));
        }
        self.inner.write_batch(batch)
    }
}

fn open_on(engine: Arc<dyn StorageEngine>) -> KResult<Kernel> {
    Kernel::open(engine, Arc::new(ManualClock::new(10_000)), 0xC0FFEE)
}

/// Take the store back to the state current `main` writes: no tenant index, no marker.
fn strip_tenant_index(engine: &dyn StorageEngine) -> usize {
    let mut b = WriteBatch::new();
    let rows = engine.scan(TENANT_INDEX).unwrap();
    for (key, _) in &rows {
        b.del(key.clone());
    }
    b.del(TENANT_INDEX_MARKER.to_vec());
    engine.write_batch(&b).unwrap();
    rows.len()
}

/// acme, globex and untenanted shop data, and acme's answer by region.
fn three_scopes(k: &Kernel) -> Vec<(String, String)> {
    shop_data(k, Some("acme"));
    shop_data(k, Some("globex"));
    shop_data(k, None);
    table(&acme_revenue(k, &["region"], &Context::default()).unwrap())
}

/// Item 7: a join target in another tenant and one that never existed take the same path: the
/// caller's tenant index misses both, and neither object is read.
#[test]
fn a_join_target_in_another_tenant_or_missing_reads_no_object() {
    let spy = Spy::over(Arc::new(MemoryEngine::new()), i64::MAX);
    let k = open_on(spy.clone()).unwrap();
    let theirs = put(
        &k,
        "shop:customer",
        Some("globex"),
        &[("region", text("US"))],
        &[],
    );
    let gone = put(
        &k,
        "shop:customer",
        Some("acme"),
        &[("region", text("XX"))],
        &[],
    );
    shop_data(&k, Some("acme"));
    for target in [theirs, gone] {
        put(
            &k,
            "shop:order",
            Some("acme"),
            &[
                ("amount", text("5.00")),
                ("status", text("paid")),
                ("placed_at", text("2026-01-11T00:00:00Z")),
            ],
            &[("placed_by", target)],
        );
    }
    let out = k.erase_many(alice(), &[gone]);
    assert!(out[0].1.is_ok(), "{out:?}");
    spy.walks.lock().unwrap().clear();
    let a = acme_revenue(&k, &["region"], &Context::default()).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("EU", "150.00"), ("IN", "30.00"), ("null", "30.00")])
    );
    assert_eq!(spy.reads_of(&theirs), 0, "another tenant's target was read");
    assert_eq!(spy.reads_of(&gone), 0, "a missing target was read");
    // the erase took the tenant entry with it; the foreign object is only in its own tenant's
    assert!(!k
        .tenant_type_contains(Some("acme"), "shop:customer", &gone)
        .unwrap());
    assert!(k
        .tenant_type_contains(Some("globex"), "shop:customer", &theirs)
        .unwrap());
    assert!(!k
        .tenant_type_contains(Some("acme"), "shop:customer", &theirs)
        .unwrap());
}

/// Item 6: every subject-scoped type walk examines only the subject's scope: a tenant's
/// entries, the untenanted ones for an unscoped subject, all of them only for an unscoped admin.
#[test]
fn a_subject_s_type_walks_examine_only_its_scope() {
    use std::sync::atomic::Ordering::SeqCst;
    let (k, reads) = crowded_by(300);
    shop_data(&k, None);
    let examined = |f: &dyn Fn()| {
        let before = reads.scanned.load(SeqCst);
        f();
        reads.scanned.load(SeqCst) - before
    };
    let acme = alice().in_tenant("acme");
    let root = Subject::with_roles("root", &["admin"]);
    assert_eq!(
        examined(&|| {
            k.scan_by_type(&acme, "shop:order").unwrap();
        }),
        4
    );
    assert_eq!(
        examined(&|| {
            k.scan_by_type_temporal(&acme, "shop:order").unwrap();
        }),
        4
    );
    assert_eq!(
        examined(&|| {
            assert!(k.type_known_to(&acme, "shop:order").unwrap());
        }),
        4
    );
    assert_eq!(
        examined(&|| {
            k.scan_by_type(&alice(), "shop:order").unwrap();
        }),
        4,
        "an unscoped subject walks the untenanted entries"
    );
    assert_eq!(
        examined(&|| {
            k.scan_by_type(&root, "shop:order").unwrap();
        }),
        308,
        "an unscoped admin walks every entry"
    );
    assert_eq!(k.koids_for(&acme, "shop:order").unwrap().len(), 4);
}

/// Item 6: a scan by type walks the subject's scope: a tenant's own rows, the untenanted rows
/// for an unscoped subject, every row for an unscoped admin.
#[test]
fn a_scan_by_type_walks_the_subject_s_scope() {
    let k = mk();
    three_scopes(&k);
    let count = |s: &Subject| k.scan_by_type(s, "shop:order").unwrap().len();
    assert_eq!(count(&alice().in_tenant("acme")), 4);
    assert_eq!(count(&alice()), 4);
    assert_eq!(count(&Subject::with_roles("root", &["admin"])), 12);
    let tenants = |s: &Subject| {
        let mut t: Vec<_> = k
            .scan_by_type(s, "shop:order")
            .unwrap()
            .into_iter()
            .map(|o| o.metadata.tenant)
            .collect();
        t.dedup();
        t
    };
    assert_eq!(
        tenants(&alice().in_tenant("acme")),
        vec![Some("acme".into())]
    );
    assert_eq!(tenants(&alice()), vec![None]);
}

/// Item 4: a store written before the tenant index existed is backfilled on open, and answers
/// as it did.
#[test]
fn a_store_without_the_tenant_index_is_backfilled_on_open() {
    let engine: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
    let k = open_on(engine.clone()).unwrap();
    let want = three_scopes(&k);
    drop(k);
    assert!(
        strip_tenant_index(&*engine) > 0,
        "no tenant index was written"
    );
    let k = open_on(engine.clone()).unwrap();
    assert!(engine.get(TENANT_INDEX_MARKER).unwrap().is_some());
    assert_eq!(
        table(&acme_revenue(&k, &["region"], &Context::default()).unwrap()),
        want
    );
}

/// Item 4: a standby cannot backfill, so a missing tenant index refuses: it never answers from
/// an empty index.
#[test]
fn a_standby_without_the_tenant_index_refuses_rather_than_answer_empty() {
    let engine: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
    three_scopes(&open_on(engine.clone()).unwrap());
    strip_tenant_index(&*engine);
    let standby =
        Kernel::open_standby(engine, Arc::new(ManualClock::new(10_000)), 0xC0FFEE).unwrap();
    let e = acme_revenue(&standby, &[], &Context::default()).unwrap_err();
    assert!(matches!(e, ExecError::Kernel(_)), "{e:?}");
}

/// Item 4: a backup taken before the backfill, restored in place under a running kernel, refuses
/// until the store is reopened; the reopen backfills and answers as before.
#[test]
fn a_backup_from_before_the_backfill_refuses_until_reopened() {
    use aikoql_storage_v2::engine::StorageAdminApi;
    let base = std::env::temp_dir().join(format!("tenant-index-restore-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (db, backup) = (base.join("db"), base.join("backup"));
    let v2 = Arc::new(aikoql_storage_v2::AikoqlStorageEngineV2::open(&db).unwrap());
    let engine: Arc<dyn StorageEngine> = v2.clone();
    let want = three_scopes(&open_on(engine.clone()).unwrap());
    strip_tenant_index(&*engine);
    v2.snapshot_to(&backup).unwrap();
    let k = open_on(engine.clone()).unwrap();
    assert_eq!(
        table(&acme_revenue(&k, &["region"], &Context::default()).unwrap()),
        want
    );
    v2.restore_from(&backup).unwrap();
    assert!(matches!(
        acme_revenue(&k, &["region"], &Context::default()),
        Err(ExecError::Kernel(_))
    ));
    drop(k);
    let k = open_on(engine).unwrap();
    assert_eq!(
        table(&acme_revenue(&k, &["region"], &Context::default()).unwrap()),
        want
    );
    drop(k);
    drop(v2);
    let _ = std::fs::remove_dir_all(&base);
}

/// Item 5: a backfill killed partway leaves no marker, and the next open finishes it.
#[test]
fn a_backfill_killed_partway_finishes_on_the_next_open() {
    let engine: Arc<dyn StorageEngine> = Arc::new(MemoryEngine::new());
    let k = open_on(engine.clone()).unwrap();
    shop_data(&k, Some("acme"));
    for i in 0..600 {
        put(
            &k,
            "shop:order",
            Some("acme"),
            &[
                ("amount", text("1.00")),
                ("status", text("paid")),
                (
                    "placed_at",
                    text(&format!("2026-03-{:02}T00:00:00Z", 1 + i % 28)),
                ),
            ],
            &[],
        );
    }
    let want = table(&acme_revenue(&k, &[], &Context::default()).unwrap());
    assert_eq!(want, pairs(&[("", "800.00")]));
    drop(k);
    strip_tenant_index(&*engine);
    assert!(open_on(Spy::over(engine.clone(), 1)).is_err());
    assert!(engine.get(TENANT_INDEX_MARKER).unwrap().is_none());
    let partial = engine.scan(TENANT_INDEX).unwrap().len();
    assert!(partial > 0, "the first page was not written");
    let k = open_on(engine.clone()).unwrap();
    let built = engine.scan(TENANT_INDEX).unwrap();
    assert!(built.len() > partial);
    assert_eq!(
        table(&acme_revenue(&k, &[], &Context::default()).unwrap()),
        want
    );
    // a rebuild derives the same tenant index the backfill built
    k.rebuild_derived_indexes().unwrap();
    assert_eq!(engine.scan(TENANT_INDEX).unwrap(), built);
    assert_eq!(
        table(&acme_revenue(&k, &[], &Context::default()).unwrap()),
        want
    );
}

/// revenue with a metric-level filter on Customer.region. A metric-level
/// filter runs in keeps BEFORE grouping (unlike the aggregate expression
/// filter, which zeroes facts after grouping), so the part forms exactly
/// the filtered groups.
fn revenue_region(id: &str, region: &str) -> MetricDef {
    let mut m = shop_b()
        .metrics
        .into_iter()
        .find(|m| m.id == "revenue")
        .unwrap();
    m.id = id.into();
    m.name = id.into();
    m.aliases.clear();
    m.filters = vec![MetricExpr::Compare {
        op: aikoql_kernel::knowledge::metric::CmpOp::Eq,
        left: Box::new(MetricExpr::Property {
            class: "Customer".into(),
            property: "region".into(),
        }),
        right: Box::new(MetricExpr::Literal {
            value: Literal::Text(region.into()),
            unit: None,
            currency: None,
        }),
    }];
    m
}

#[test]
fn derived_union_counts_against_max_groups() {
    // each part's metric-level filter keeps one region, so each part forms
    // exactly one group and the union forms two: the union is a budget
    // boundary exactly like a base grouping
    let k = mk();
    shop_data(&k, None);
    let mut share = ratio("share", "rev_eu", "rev_in");
    share.dimensions = vec!["region".into()];
    let mut d = with(vec![share]);
    d.metrics.push(revenue_region("rev_eu", "EU"));
    d.metrics.push(revenue_region("rev_in", "IN"));
    let ctx = Context {
        limits: Limits {
            max_groups: 1,
            ..Limits::default()
        },
        ..Context::default()
    };
    let err = run_on(&k, &d, &ask("share", &["region"]), &ctx).unwrap_err();
    assert!(matches!(err, ExecError::Groups { limit: 1 }), "{err:?}");
    let a = run_on(&k, &d, &ask("share", &["region"]), &Context::default()).unwrap();
    assert_eq!(table(&a), pairs(&[("EU", "null"), ("IN", "0.000000")]));
    // the union counts into Usage.groups (removing the update fails this)
    assert_eq!(a.usage.groups, 2);
}
