//! PR 11 C5a: a metric plan run against a real kernel. Rows come from one pinned snapshot, joins
//! follow stored edges (a row with no edge keeps its fact under a null dimension; a row with two
//! edges for one join is an error, never a double count), rows are the caller's in its tenant, a
//! hidden column refuses before any read, and a group no aggregate counts a row in is not listed.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, Literal};
use aikoql_kernel::knowledge::metric_plan::Finding;
use aikoql_kernel::knowledge::metric_plan::{plan, Category, FilterOp, QuestionFilter, TimeWindow};
use aikoql_kernel::knowledge::metric_plan::{MetricPlan, Question};
use aikoql_kernel::metric_exec::{
    answerable, query, run, Answer, Context, ExecError, Limits, Provenance,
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
        &Context::default(),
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
    let a = run(&k, &root, Some("acme"), &shop_b(), &p, &Context::default()).unwrap();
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
    };
    let asked = Limits {
        max_rows_read: 1_000,
        max_rows_per_group: 5,
        max_groups: 20,
        max_bytes: 10,
        deadline_ms: Some(7),
    };
    assert_eq!(
        server.lower(&asked),
        Limits {
            max_rows_read: 100,
            max_rows_per_group: 5,
            max_groups: 10,
            max_bytes: 10,
            deadline_ms: Some(7),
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
    // reading 0 starts the timer, reading 1 is the first part's first read: the write lands
    // after the snapshot is pinned and before the second part lists its rows
    let clock = WriteOnRead {
        k: k.clone(),
        calls: Default::default(),
        at: 1,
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
    let d = shop_b();
    let ontology = Some((KOID::from_bytes([7; aikoql_kernel::KOID_LEN]), 7));
    let zones = Zones;
    let ctx = Context {
        ontology,
        zones: Some(&zones),
        ..Default::default()
    };
    let a = run(&k, &alice(), None, &d, &planned(&ask("aov", &[])), &ctx).unwrap();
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
fn a_semi_additive_metric_is_not_summed_before_it_is_supported() {
    let k = mk();
    shop_data(&k, None);
    let mut d = shop_b();
    d.metrics[0].aggregation = Some(Aggregation::SemiAdditive {
        non_additive_over: vec!["region".into()],
    });
    let mut q = ask("revenue", &[]);
    q.time = Some(TimeWindow {
        grain: Some("month".into()),
        ..Default::default()
    });
    let p = plan(&d, &q).unwrap();
    let r = run(&k, &alice(), None, &d, &p, &Context::default());
    assert!(matches!(r, Err(ExecError::Unsupported(_))), "{r:?}");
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
