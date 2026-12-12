//! PR 11 C5a: a metric plan run against a real kernel. Rows come from one pinned snapshot, joins
//! follow stored edges (a row with no edge keeps its fact under a null dimension; a row with two
//! edges for one join is an error, never a double count), rows are the caller's in its tenant, a
//! hidden column refuses before any read, and a group no aggregate counts a row in is not listed.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::Literal;
use aikoql_kernel::knowledge::metric_plan::{plan, Category, FilterOp, QuestionFilter, TimeWindow};
use aikoql_kernel::knowledge::metric_plan::{MetricPlan, Question};
use aikoql_kernel::metric_exec::{run, Answer, ExecError, Limits};
use aikoql_kernel::*;
use ontology_shop::shop_b;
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
        None,
        &Limits::default(),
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
            None,
            &Limits::default(),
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
            None,
            &Limits { max_rows_read: n },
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
            None,
            &Limits { max_rows_read: n },
        )
    };
    assert!(by_region(6).is_ok());
    assert!(matches!(by_region(5), Err(ExecError::RowsRead { .. })));
}

#[test]
fn a_derived_metric_is_not_run_by_this_executor_yet() {
    let k = mk();
    let mut d = shop_b();
    d.metrics
        .iter_mut()
        .find(|m| m.id == "aov")
        .unwrap()
        .on_empty = Some(OnEmpty::Zero);
    let p = plan(&d, &ask("aov", &[])).unwrap();
    assert!(matches!(
        run(&k, &alice(), None, &d, &p, None, &Limits::default()),
        Err(ExecError::Unsupported(_))
    ));
}

#[test]
fn a_caller_scoped_to_one_tenant_may_not_name_another() {
    let k = mk();
    shop_data(&k, Some("acme"));
    let mut bob = alice();
    bob.tenant = Some("globex".into());
    let p = planned(&ask("revenue", &[]));
    assert!(matches!(
        run(
            &k,
            &bob,
            Some("acme"),
            &shop_b(),
            &p,
            None,
            &Limits::default()
        ),
        Err(ExecError::Invalid(_))
    ));
    // with no tenant named, the caller's own scope applies: globex has no orders
    let a = run(&k, &bob, None, &shop_b(), &p, None, &Limits::default()).unwrap();
    assert_eq!(table(&a), pairs(&[("", "0.00")]));
}

#[test]
fn naming_a_tenant_never_widens_an_unscoped_caller() {
    let k = mk();
    shop_data(&k, Some("acme"));
    let p = planned(&ask("revenue", &[]));
    // an unscoped caller without the admin role reads untenanted rows only: naming acme is no
    // door into it
    let a = run(
        &k,
        &alice(),
        Some("acme"),
        &shop_b(),
        &p,
        None,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(table(&a), pairs(&[("", "0.00")]));
    assert_eq!(a.groups[0].rows, 0);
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
    let a = run(
        &k,
        &root,
        Some("acme"),
        &shop_b(),
        &p,
        None,
        &Limits::default(),
    )
    .unwrap();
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
            None,
            &Limits { max_rows_read: n },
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
