//! RED TEAM (PR #78 at 06367e7f): attacks on metric planning and execution through the kernel's
//! public API only (`metric_plan::plan`, `metric_exec::{answerable, query, run}`, `Limits`,
//! `Context`). Each test asserts a documented claim. A test marked `REDTEAM FAIL` broke the claim
//! when written and is kept failing until the product is fixed; a test marked `KNOWN` is the
//! snapshot/live-index gap another change is fixing; every other test is a regression pin.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, Literal};
use aikoql_kernel::knowledge::metric_plan::{
    plan, Category, FilterOp, MetricPlan, PlanBody, Question, QuestionFilter, TimeWindow,
};
use aikoql_kernel::metric_exec::{answerable, query, run, Answer, Context, ExecError, Limits};
use aikoql_kernel::*;
use ontology_shop::{agg, class, mapping, metric, prop, shop_b};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::Arc;

// ---------------------------------------------------------------- fixtures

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

fn meta(ty: &str, tenant: Option<&str>) -> Metadata {
    Metadata {
        type_name: ty.into(),
        tenant: tenant.map(String::from),
        schema_version: 1,
        tags: vec![],
    }
}

fn put_req(
    k: &Kernel,
    ty: &str,
    tenant: Option<&str>,
    props: &[(&str, Value)],
    edges: &[(&str, KOID)],
    security: Option<SecurityDescriptor>,
) -> KResult<Remembered> {
    let mut req = RememberRequest::create(alice(), meta(ty, tenant));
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
    req.security = security;
    k.remember(req)
}

fn put(
    k: &Kernel,
    ty: &str,
    tenant: Option<&str>,
    props: &[(&str, Value)],
    edges: &[(&str, KOID)],
) -> KOID {
    put_req(k, ty, tenant, props, edges, None).unwrap().koid
}

fn order(k: &Kernel, tenant: Option<&str>, amount: &str, at: &str, by: Option<KOID>) -> KOID {
    let edges: Vec<(&str, KOID)> = by.map(|c| ("placed_by", c)).into_iter().collect();
    put(
        k,
        "shop:order",
        tenant,
        &[
            ("amount", text(amount)),
            ("status", text("paid")),
            ("placed_at", text(at)),
        ],
        &edges,
    )
}

/// Two customers (EU smb, IN ent) and four paid orders: EU 100 + 50, IN 30, and 20 with no
/// customer. Revenue: 200.00.
fn shop_data(k: &Kernel, tenant: Option<&str>) -> Vec<KOID> {
    let c = |region: &str, segment: &str| {
        put(
            k,
            "shop:customer",
            tenant,
            &[("region", text(region)), ("segment", text(segment))],
            &[],
        )
    };
    let (c1, c2) = (c("EU", "smb"), c("IN", "ent"));
    vec![
        order(k, tenant, "100.00", "2026-01-10T12:00:00Z", Some(c1)),
        order(k, tenant, "50.00", "2026-01-20T12:00:00Z", Some(c1)),
        order(k, tenant, "30.00", "2026-02-03T12:00:00Z", Some(c2)),
        order(k, tenant, "20.00", "2026-02-05T12:00:00Z", None),
    ]
}

fn ask(metric: &str, group_by: &[&str]) -> Question {
    Question {
        metric: metric.into(),
        group_by: group_by.iter().map(|g| g.to_string()).collect(),
        ..Default::default()
    }
}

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

fn run_on(k: &Kernel, d: &OntologyDef, q: &Question, ctx: &Context) -> Result<Answer, ExecError> {
    let p = plan(d, q).unwrap_or_else(|e| panic!("{e:?}"));
    run(k, &alice(), None, d, &p, ctx)
}

/// A clock one millisecond further on at every read.
struct Step(AtomicU64);

impl Clock for Step {
    fn millis(&self) -> u64 {
        1_000 + self.0.fetch_add(1, SeqCst)
    }
}

/// A clock that never moves.
struct Frozen;

impl Clock for Frozen {
    fn millis(&self) -> u64 {
        5_000
    }
}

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

fn ny() -> Context<'static> {
    Context {
        zones: Some(&NewYork),
        ..Default::default()
    }
}

/// A deny-read policy on `properties` of `resource_type` for alice.
fn hide(k: &Kernel, resource_type: &str, properties: &[&str]) {
    let mut req = RememberRequest::create(
        Subject::with_roles("root", &["admin"]),
        meta("aikoql:policy", None),
    );
    for (key, v) in [
        (
            "name",
            text(&format!("hide-{resource_type}-{}", properties.join("-"))),
        ),
        ("effect", text("deny")),
        ("principal", text("alice")),
        ("action", text("read")),
        ("resource_type", text(resource_type)),
        (
            "properties",
            Value::List(properties.iter().map(|p| text(p)).collect()),
        ),
    ] {
        req.properties.insert(key.into(), v);
    }
    k.remember(req).unwrap();
}

/// Balances of accounts (semi-additive `closing` / `closing_cf`) over a DateTime `as_of`.
fn balance_def() -> OntologyDef {
    let mut d = shop_b();
    class(
        &mut d,
        "Balance",
        &[
            ("account_id", "Text"),
            ("as_of", "DateTime"),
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
    for (id, period) in [
        ("closing", PeriodValue::LastInPeriod),
        ("closing_cf", PeriodValue::CarryForward),
    ] {
        let mut m = metric(
            id,
            agg(AggFunc::Sum, prop("Balance", "balance")),
            Aggregation::SemiAdditive {
                non_additive_over: vec!["time".into()],
                period_value: period,
                entity: SemanticRef::Property {
                    class: "Balance".into(),
                    property: "account_id".into(),
                },
            },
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

fn balance(k: &Kernel, account: &str, by: KOID, as_of: &str, amount: &str) -> KOID {
    put(
        k,
        "shop:balance",
        None,
        &[
            ("account_id", text(account)),
            ("as_of", text(as_of)),
            ("balance", text(amount)),
        ],
        &[("held_by", by)],
    )
}

fn grained(metric: &str, grain: &str, window: Option<(&str, &str)>) -> Question {
    let mut q = ask(metric, &[]);
    q.time = Some(TimeWindow {
        from: window.map(|w| w.0.to_string()),
        to: window.map(|w| w.1.to_string()),
        grain: Some(grain.into()),
    });
    q
}

/// Every string an error shows a surface: its Debug form, its code and its findings.
fn shown(e: &ExecError) -> String {
    format!("{e:?} {} {:?}", e.code(), e.findings())
}

/// What a surface returns for an error: its code, and its findings or its message.
fn surfaced(e: &ExecError) -> String {
    let f: Vec<String> = e.findings().into_iter().map(|f| f.message).collect();
    match e {
        ExecError::Invalid(m) => format!("{} {m}", e.code()),
        _ => format!("{} {}", e.code(), f.join("; ")),
    }
}

/// `Order.status = "paid"`: a valid metric filter no published shop ontology has.
fn paid_only() -> MetricExpr {
    MetricExpr::Compare {
        op: aikoql_kernel::knowledge::metric::CmpOp::Eq,
        left: Box::new(prop("Order", "status")),
        right: Box::new(ontology_shop::lit(Literal::Text("paid".into()))),
    }
}

// ======================================================== 1. forgery: plans, ontologies

/// Class 1 (forgery). A plan made from ontology A runs only against an ontology that plans its
/// question the same way: B with the same metric ids but a changed definition, a container
/// moved, or a column remapped is refused before any read (a zero row budget proves no read).
#[test]
fn rt_plan_from_ontology_a_is_refused_on_ontology_b_with_the_same_ids() {
    let k = mk();
    shop_data(&k, None);
    let a = shop_b();
    let q = ask("revenue", &["region"]);
    let p = plan(&a, &q).unwrap();
    let no_reads = Context {
        limits: Limits {
            max_rows_read: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut changed_metric = shop_b();
    changed_metric
        .metrics
        .iter_mut()
        .find(|m| m.id == "revenue")
        .unwrap()
        .filters = vec![paid_only()];
    let mut moved = shop_b();
    moved
        .mappings
        .iter_mut()
        .find(|m| m.class == "Order")
        .unwrap()
        .physical_type = "shop:secret_order".into();
    let mut remapped = shop_b();
    for m in remapped
        .mappings
        .iter_mut()
        .filter(|m| m.class == "Customer")
    {
        m.physical_type = "shop:order".into();
    }
    for (what, b) in [
        ("metric", changed_metric),
        ("container", moved),
        ("remap", remapped),
    ] {
        match run(&k, &alice(), None, &b, &p, &no_reads) {
            Err(ExecError::Invalid(_)) => {}
            other => panic!("{what}: a plan from A ran on B: {other:?}"),
        }
    }
    // the same content under A's ids runs
    assert!(run(&k, &alice(), None, &a, &p, &Context::default()).is_ok());
}

/// REDTEAM FAIL — class 1 (forgery) / class 7 (consistency).
/// Claim: "One answer is read at one pinned snapshot and one ontology version that was active at
/// it"; "the answer is computed from the ontology version in `provenance.ontology`".
/// `run` is `pub` and takes the ontology and `Context.ontology` from the caller without checking
/// them against the store: a definition no one published runs, and the provenance names
/// whatever (koid, version) the caller wrote. The kernel is the lowest layer every surface goes
/// through (checklist item 2), so the claim should hold here.
#[test]
fn rt_redteam_fail_provenance_names_an_ontology_the_answer_was_not_computed_from() {
    let k = mk();
    shop_data(&k, None);
    // an ontology never stored: "revenue" gains a filter no published version has
    let mut forged = shop_b();
    forged
        .metrics
        .iter_mut()
        .find(|m| m.id == "revenue")
        .unwrap()
        .filters = vec![paid_only()];
    let claimed = (KOID::from_bytes([0xAB; 16]), 42);
    let ctx = Context {
        ontology: Some(claimed),
        snapshot: Some(k.snapshot_now()),
        ..Default::default()
    };
    let q = ask("revenue", &[]);
    let r = query(&k, &alice(), None, &forged, &q, &ctx);
    assert!(
        r.is_err(),
        "an unpublished ontology answered under provenance {:?}",
        r.map(|a| a.provenance.ontology)
    );
}

/// REDTEAM FAIL — class 7 (consistency).
/// Claim: the ontology version used "was the active one at that snapshot". A snapshot taken
/// before any ontology existed (no ontology is stored at all here) still answers with the
/// caller's definitions and a provenance naming an ontology.
#[test]
fn rt_redteam_fail_a_snapshot_before_any_ontology_existed_still_answers() {
    let k = mk();
    let before = k.snapshot_now();
    shop_data(&k, None);
    let ctx = Context {
        ontology: Some((KOID::from_bytes([0x11; 16]), 1)),
        snapshot: Some(before),
        ..Default::default()
    };
    let r = query(&k, &alice(), None, &shop_b(), &ask("revenue", &[]), &ctx);
    assert!(
        r.is_err(),
        "a snapshot with no active ontology answered: {:?}",
        r.map(|a| (table(&a), a.provenance))
    );
}

/// Class 1. A plan edited part by part (a derived plan's part swapped for another metric's
/// plan) never runs.
#[test]
fn rt_a_derived_plan_with_a_swapped_part_is_refused() {
    let k = mk();
    shop_data(&k, None);
    let d = shop_b();
    let mut p = plan(&d, &ask("aov", &[])).unwrap();
    let other = plan(&d, &ask("line_revenue", &[])).unwrap();
    if let PlanBody::Derived(parts) = &mut p.body {
        parts[0] = other;
    } else {
        panic!("aov is derived");
    }
    assert!(matches!(
        run(&k, &alice(), None, &d, &p, &Context::default()),
        Err(ExecError::Invalid(_))
    ));
}

// ======================================================== 2. tenants

/// Class 6. A plan is tenant-free: built while asking for acme and run as globex, it reads only
/// globex's rows, and the answer and usage equal a store holding globex alone.
#[test]
fn rt_a_plan_built_for_one_tenant_run_as_another_sees_only_the_other() {
    let k = mk();
    shop_data(&k, Some("acme"));
    order(&k, Some("acme"), "777.00", "2026-01-01T00:00:00Z", None);
    shop_data(&k, Some("globex"));
    let d = shop_b();
    let acme_plan = answerable(
        &k,
        &alice().in_tenant("acme"),
        Some("acme"),
        &d,
        &ask("revenue", &["region"]),
        &Context::default(),
    )
    .unwrap();
    let g = run(
        &k,
        &alice().in_tenant("globex"),
        Some("globex"),
        &d,
        &acme_plan,
        &Context::default(),
    )
    .unwrap();
    let alone = mk();
    shop_data(&alone, Some("globex"));
    let want = run(
        &alone,
        &alice().in_tenant("globex"),
        Some("globex"),
        &d,
        &acme_plan,
        &Context::default(),
    )
    .unwrap();
    assert_eq!(table(&g), table(&want));
    assert_eq!(g.usage, want.usage);
}

/// Class 6. A caller scoped to one tenant naming another is refused, and the refusal names
/// neither tenant and is the same whether the other tenant exists or not.
#[test]
fn rt_naming_another_tenant_is_refused_without_disclosing_it() {
    let k = mk();
    shop_data(&k, Some("acme"));
    shop_data(&k, Some("globex"));
    let d = shop_b();
    let q = ask("revenue", &[]);
    let p = plan(&d, &q).unwrap();
    let as_acme = alice().in_tenant("acme");
    let exists = run(&k, &as_acme, Some("globex"), &d, &p, &Context::default()).unwrap_err();
    let absent = run(&k, &as_acme, Some("nobody"), &d, &p, &Context::default()).unwrap_err();
    assert_eq!(shown(&exists), shown(&absent));
    assert!(!shown(&exists).contains("globex") && !shown(&exists).contains("acme"));
    assert_eq!(exists.code(), "invalid_question");
}

/// REDTEAM FAIL — class 6 (cross-tenant signals), class 10 (a written-down limit on a tenant
/// boundary). Claim: "no refusal discloses another tenant's counts or existence".
/// The server cap `max_index_entries` counts every tenant's type-index entries. With acme's data
/// fixed, whether acme's question answers or is refused `scan_limit` depends only on how many
/// orders globex holds. acme controls its own row count, so by adding its own rows until the
/// refusal flips it learns `cap - own` = globex's count exactly (and watches it change).
#[test]
fn rt_redteam_fail_scan_limit_flips_on_another_tenant_s_row_count() {
    let cap = Context {
        limits: Limits {
            max_index_entries: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    let outcome = |globex_orders: usize| {
        let k = mk();
        shop_data(&k, Some("acme"));
        for i in 0..globex_orders {
            order(
                &k,
                Some("globex"),
                "1.00",
                &format!("2026-01-{:02}T00:00:00Z", 1 + i % 28),
                None,
            );
        }
        let r = run(
            &k,
            &alice().in_tenant("acme"),
            Some("acme"),
            &shop_b(),
            &plan(&shop_b(), &ask("revenue", &[])).unwrap(),
            &cap,
        );
        r.map(|a| table(&a)).map_err(|e| e.code())
    };
    let quiet = outcome(0);
    let crowded = outcome(7);
    assert_eq!(quiet, Ok(pairs(&[("", "200.00")])));
    assert_eq!(
        quiet, crowded,
        "acme's outcome moved with globex's row count alone"
    );
}

/// REDTEAM FAIL — class 6 (cross-tenant signals: timing).
/// Claim: "no refusal discloses another tenant's counts"; "the deadline is the bound a question
/// sets on its own work". A question may lower `deadline_ms`, and the deadline is checked once
/// per index page, whose number grows with other tenants' entries. On a clock that moves one
/// millisecond per read (a deterministic stand-in for wall time), the same acme question with
/// the same acme data answers or is refused `evidence_insufficient` depending only on globex's
/// row count: the deadline acts as the index cap a question must never move.
#[test]
fn rt_redteam_fail_a_lowered_deadline_flips_on_another_tenant_s_row_count() {
    let outcome = |globex_orders: usize| {
        let k = mk();
        shop_data(&k, Some("acme"));
        for i in 0..globex_orders {
            order(
                &k,
                Some("globex"),
                "1.00",
                &format!("2026-01-{:02}T00:00:00Z", 1 + i % 28),
                None,
            );
        }
        let clock = Step(AtomicU64::new(0));
        let ctx = Context {
            limits: Limits {
                deadline_ms: Some(6),
                ..Default::default()
            },
            clock: Some(&clock),
            ..Default::default()
        };
        run(
            &k,
            &alice().in_tenant("acme"),
            Some("acme"),
            &shop_b(),
            &plan(&shop_b(), &ask("revenue", &[])).unwrap(),
            &ctx,
        )
        .map(|a| table(&a))
        .map_err(|e| e.code())
    };
    let quiet = outcome(0);
    assert_eq!(quiet, Ok(pairs(&[("", "200.00")])));
    assert_eq!(
        quiet,
        outcome(3_000),
        "acme's outcome moved with globex's row count alone"
    );
}

/// KNOWN (snapshot/live-index gap) — class 7 and class 6. A question pinned to a snapshot at
/// which the index held 4 entries is refused `scan_limit` because another tenant wrote after the
/// snapshot: the walk counts the live index, not the one at the snapshot.
#[test]
fn rt_known_entries_written_after_the_snapshot_count_against_the_index_cap() {
    let k = mk();
    shop_data(&k, Some("acme"));
    let s = k.snapshot_now();
    for i in 0..7 {
        order(
            &k,
            Some("globex"),
            "1.00",
            &format!("2026-01-{:02}T00:00:00Z", 1 + i),
            None,
        );
    }
    let ctx = Context {
        snapshot: Some(s),
        limits: Limits {
            max_index_entries: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    let r = run(
        &k,
        &alice().in_tenant("acme"),
        Some("acme"),
        &shop_b(),
        &plan(&shop_b(), &ask("revenue", &[])).unwrap(),
        &ctx,
    );
    assert_eq!(
        r.map(|a| table(&a)).map_err(|e| e.code()),
        Ok(pairs(&[("", "200.00")])),
        "the index at the snapshot held 4 entries"
    );
}

// ======================================================== 3. masking

/// Class 6. Grouping by, filtering on, or windowing over a column the caller may not read is
/// refused `source_inaccessible` before any read, and the refusal is the same whatever the
/// hidden values are or the filter literal names: no group key or total leaks.
#[test]
fn rt_hidden_columns_refuse_group_by_filter_and_window_without_leaking() {
    let refusal = |data: &dyn Fn(&Kernel), q: &Question| {
        let k = mk();
        data(&k);
        hide(&k, "shop:customer", &["region", "segment"]);
        hide(&k, "shop:order", &["placed_at"]);
        let d = shop_b();
        let e = query(&k, &alice(), None, &d, q, &Context::default()).unwrap_err();
        assert!(matches!(&e, ExecError::Refused(_)), "{e:?}");
        let f = e.findings();
        assert!(
            f.iter().all(|f| f.category == Category::SourceInaccessible),
            "{f:?}"
        );
        shown(&e)
    };
    let filtered = |value: &str| {
        let mut q = ask("revenue", &[]);
        q.filters = vec![QuestionFilter {
            dimension: "region".into(),
            op: FilterOp::Eq,
            value: Literal::Text(value.into()),
        }];
        q
    };
    let mut windowed = ask("revenue", &[]);
    windowed.time = Some(TimeWindow {
        from: Some("2026-01-01".into()),
        to: Some("2026-01-15".into()),
        grain: None,
    });
    let few = |k: &Kernel| {
        shop_data(k, None);
    };
    let many = |k: &Kernel| {
        shop_data(k, None);
        shop_data(k, None);
        let c = put(
            k,
            "shop:customer",
            None,
            &[("region", text("ZZ-SECRET"))],
            &[],
        );
        order(k, None, "99999.00", "2026-01-02T00:00:00Z", Some(c));
    };
    for q in [
        ask("revenue", &["region"]),
        filtered("EU"),
        filtered("ZZ-SECRET"),
        filtered("nonexistent"),
        windowed,
    ] {
        let a = refusal(&few, &q);
        let b = refusal(&many, &q);
        assert_eq!(a, b, "a refusal moved with hidden data");
        assert!(!a.contains("ZZ-SECRET") && !a.contains("EU") && !a.contains("99999"));
    }
}

/// Class 6. A row the caller may not read (object ACL deny) is neither counted nor charged:
/// answer and usage equal a store without it.
#[test]
fn rt_an_acl_denied_row_changes_neither_answer_nor_usage() {
    let k = mk();
    shop_data(&k, None);
    let deny = SecurityDescriptor {
        owner: "bob".into(),
        acl: vec![AclEntry {
            principal: "alice".into(),
            action: Action::Read,
            effect: Effect::Deny,
        }],
        classification: None,
    };
    let mut req = RememberRequest::create(Subject::new("bob"), meta("shop:order", None));
    for (key, v) in [
        ("amount", text("5000.00")),
        ("status", text("paid")),
        ("placed_at", text("2026-01-03T00:00:00Z")),
    ] {
        req.properties.insert(key.into(), v);
    }
    req.security = Some(deny);
    k.remember(req).unwrap();
    let plain = mk();
    shop_data(&plain, None);
    let d = shop_b();
    let q = ask("revenue", &[]);
    let a = run_on(&k, &d, &q, &Context::default()).unwrap();
    let b = run_on(&plain, &d, &q, &Context::default()).unwrap();
    assert_eq!(table(&a), table(&b));
    assert_eq!(a.usage, b.usage);
}

// ======================================================== 4. time

/// REDTEAM FAIL — class 8 (error classification: a failed parse turns into "no time").
/// Claim (metric_eval module doc): "a stored value is read by its property's declared kind, and
/// anything else is refused by class, property and kind, never by its value"; semi-additive
/// "rows are ordered by their full time". A DateTime balance stored with a leap second, an
/// over-long fraction, an out-of-range offset or plain garbage is silently treated as having no
/// time: the closing balance falls back to an older row instead of being refused
/// `stored_value_invalid`.
#[test]
fn rt_redteam_fail_an_unparseable_time_on_a_semi_additive_row_is_silently_dropped() {
    let mut silent = Vec::new();
    for bad in [
        "2026-01-31T23:59:60Z",
        "2026-01-31T10:00:00.1234567890Z",
        "2026-01-31T10:00:00+24:00",
        "garbage",
    ] {
        let k = mk();
        let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
        balance(&k, "A1", c, "2026-01-10T10:00:00Z", "100.00");
        balance(&k, "A1", c, bad, "999.00");
        let r = query(
            &k,
            &alice(),
            None,
            &balance_def(),
            &grained("closing", "month", None),
            &ny(),
        );
        match r {
            Err(e) if e.code() == "stored_value_invalid" => {
                assert!(!shown(&e).contains(bad), "the stored value is echoed")
            }
            other => silent.push(format!("{bad}: {:?}", other.map(|a| table(&a)))),
        }
    }
    assert!(
        silent.is_empty(),
        "unparseable times were not refused: {silent:#?}"
    );
}

/// REDTEAM FAIL — class 8. The additive path: an order whose DateTime `placed_at` cannot be
/// parsed is put in a null time bucket (its amount still counted) instead of being refused.
#[test]
fn rt_redteam_fail_an_unparseable_time_on_an_additive_row_lands_in_a_null_bucket() {
    let k = mk();
    shop_data(&k, None);
    order(&k, None, "5.00", "2026-01-31T23:59:60Z", None);
    let r = query(
        &k,
        &alice(),
        None,
        &shop_b(),
        &grained("revenue", "month", None),
        &Context::default(),
    );
    match r {
        Err(e) => assert_eq!(e.code(), "stored_value_invalid", "{e:?}"),
        Ok(a) => panic!("an unparseable DateTime was bucketed: {:?}", table(&a)),
    }
}

/// REDTEAM FAIL — class 8. A date-only text stored in a DateTime property is read as a Date, not
/// refused: it sorts before every instant of its day, so the latest balance of that day is
/// decided by the value's shape, not its time.
#[test]
fn rt_redteam_fail_a_date_stored_in_a_datetime_property_is_not_refused() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    balance(&k, "A1", c, "2026-02-10T10:00:00Z", "7.00");
    balance(&k, "A1", c, "2026-02-10", "5.00");
    let r = query(
        &k,
        &alice(),
        None,
        &balance_def(),
        &grained("closing", "month", None),
        &ny(),
    );
    match r {
        Err(e) => assert_eq!(e.code(), "stored_value_invalid", "{e:?}"),
        Ok(a) => panic!("a Date in a DateTime property was read: {:?}", table(&a)),
    }
}

/// Class 7 (semi-additive ordering). The same instant written with different offsets or
/// fraction lengths ties; one nanosecond apart does not.
#[test]
fn rt_the_same_instant_in_any_spelling_ties_and_a_nanosecond_apart_does_not() {
    for (a, b) in [
        ("2026-02-10T10:00:00Z", "2026-02-10T05:00:00-05:00"),
        ("2026-02-10T10:00:00Z", "2026-02-10T15:30:00+05:30"),
        ("2026-02-10T10:00:00.5Z", "2026-02-10T10:00:00.500000000Z"),
        ("2026-02-10T10:00:00z", "2026-02-10t10:00:00Z"),
    ] {
        let k = mk();
        let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
        balance(&k, "A1", c, a, "1.00");
        balance(&k, "A1", c, b, "2.00");
        let e = query(
            &k,
            &alice(),
            None,
            &balance_def(),
            &grained("closing", "month", None),
            &ny(),
        )
        .unwrap_err();
        assert_eq!(e.code(), "semi_additive_tie", "{a} vs {b}: {e:?}");
    }
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    balance(&k, "A1", c, "2026-02-10T05:00:00.000000001-05:00", "2.00");
    balance(&k, "A1", c, "2026-02-10T10:00:00Z", "1.00");
    let a = query(
        &k,
        &alice(),
        None,
        &balance_def(),
        &grained("closing", "month", None),
        &ny(),
    )
    .unwrap();
    assert_eq!(table(&a), pairs(&[("2026-02-01", "2.00")]));
}

/// Class 5. A carry-forward window to the year 9999 at day grain ends in a typed budget refusal,
/// never an unbounded walk or allocation.
#[test]
fn rt_carry_forward_to_the_end_of_time_is_bounded() {
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    balance(&k, "A1", c, "2026-01-10T10:00:00Z", "100.00");
    let ctx = Context {
        zones: Some(&NewYork),
        limits: Limits {
            max_groups: 1_000,
            max_bytes: 1 << 20,
            ..Default::default()
        },
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let e = query(
        &k,
        &alice(),
        None,
        &balance_def(),
        &grained("closing_cf", "day", Some(("2026-01-01", "9999-12-01"))),
        &ctx,
    )
    .unwrap_err();
    assert_eq!(e.code(), "evidence_insufficient", "{e:?}");
    assert!(started.elapsed().as_secs() < 30);
}

// ======================================================== 5. values

/// Class 8. NaN, infinities and a float sum past f64::MAX are typed errors, never a NaN or an
/// infinite answer (which JSON would render as null, like an all-null group).
#[test]
fn rt_non_finite_floats_are_typed_errors() {
    let mut d = shop_b();
    let amount = d.property_defs.get_mut("amount").unwrap();
    amount.decimal = None;
    amount.currency = None;
    for values in [
        vec![Value::Float(f64::NAN)],
        vec![Value::Float(f64::INFINITY)],
        vec![Value::Float(f64::NEG_INFINITY)],
        vec![Value::Float(f64::MAX), Value::Float(f64::MAX)],
    ] {
        let k = mk();
        for v in &values {
            put(
                &k,
                "shop:order",
                None,
                &[
                    ("amount", v.clone()),
                    ("status", text("paid")),
                    ("placed_at", text("2026-01-02T00:00:00Z")),
                ],
                &[],
            );
        }
        let r = run_on(&k, &d, &ask("revenue", &[]), &Context::default());
        match r {
            Err(e) => assert!(
                ["overflow", "stored_value_invalid"].contains(&e.code()),
                "{values:?}: {e:?}"
            ),
            Ok(a) => panic!("{values:?} answered {:?}", table(&a)),
        }
    }
}

/// Class 8. Huge, exponent and non-numeric decimal texts in a decimal column are typed errors
/// naming no value; a huge decimal filter literal is invalid and is not echoed.
#[test]
fn rt_huge_and_malformed_decimals_are_typed_errors_naming_no_value() {
    let huge = "9".repeat(5_000);
    for bad in [
        huge.as_str(),
        "1e400",
        "NaN",
        "Infinity",
        "0x10",
        "1_000.00",
    ] {
        let k = mk();
        order(&k, None, bad, "2026-01-02T00:00:00Z", None);
        let e = run_on(&k, &shop_b(), &ask("revenue", &[]), &Context::default()).unwrap_err();
        assert!(
            ["overflow", "stored_value_invalid"].contains(&e.code()),
            "{}: {e:?}",
            &bad[..bad.len().min(16)]
        );
        assert!(shown(&e).len() < 1_024 && !shown(&e).contains(bad));
    }
    let k = mk();
    shop_data(&k, None);
    let mut q = ask("revenue", &[]);
    let lit = "8".repeat(100_000);
    q.filters = vec![QuestionFilter {
        dimension: "region".into(),
        op: FilterOp::Gt,
        value: Literal::Decimal(lit.clone()),
    }];
    let e = query(&k, &alice(), None, &shop_b(), &q, &Context::default()).unwrap_err();
    assert!(
        shown(&e).len() < 1_024 && !shown(&e).contains(&lit[..64]),
        "{}",
        &shown(&e)[..200.min(shown(&e).len())]
    );
}

// ======================================================== 6. questions

/// Class 5 / 6. A megabyte metric id, 32 huge Unicode dimension ids and 64 huge filters get a
/// small typed refusal that repeats nothing the caller sent.
#[test]
fn rt_huge_unicode_questions_get_a_small_reply_that_echoes_nothing() {
    let k = mk();
    shop_data(&k, None);
    let marker = "\u{202E}ЖevilЖ";
    let big = |i: usize| format!("{i}{}", marker.repeat(4_000));
    let q = Question {
        metric: marker.repeat(60_000),
        group_by: (0..32).map(big).collect(),
        filters: (0..64)
            .map(|i| QuestionFilter {
                dimension: big(i),
                op: FilterOp::Eq,
                value: Literal::Text(big(i)),
            })
            .collect(),
        time: Some(TimeWindow {
            from: Some(marker.repeat(1_000)),
            to: None,
            grain: Some(marker.into()),
        }),
    };
    let e = query(&k, &alice(), None, &shop_b(), &q, &Context::default()).unwrap_err();
    let s = surfaced(&e);
    assert!(
        s.len() < 4_096,
        "a {}-byte reply: {}",
        s.len(),
        &s[..s.len().min(600)]
    );
    assert!(!s.contains("evil"), "the question is echoed");
    // a known metric with huge unknown dimensions: still small, still no echo
    let mut q = ask("revenue", &[]);
    q.group_by = (0..32).map(big).collect();
    let e = query(&k, &alice(), None, &shop_b(), &q, &Context::default()).unwrap_err();
    let s = surfaced(&e);
    assert!(s.len() < 4_096, "a {}-byte reply", s.len());
    assert!(
        !s.contains("evil"),
        "the question is echoed: {}",
        &s[..s.len().min(300)]
    );
}

/// Class 1. A confusable, NUL-carrying or padded metric id never resolves to the real metric.
#[test]
fn rt_confusable_metric_ids_do_not_resolve() {
    let k = mk();
    shop_data(&k, None);
    for id in ["rеvenue", "revenue\u{0}", "revenue\u{200B}", "ｒevenue"] {
        let e = query(
            &k,
            &alice(),
            None,
            &shop_b(),
            &ask(id, &[]),
            &Context::default(),
        )
        .unwrap_err();
        assert!(
            matches!(&e, ExecError::Refused(f) if f.iter().any(|f| matches!(
                f.category,
                Category::ConceptAbsent | Category::MetricUndefined
            ))),
            "{id:?}: {e:?}"
        );
    }
}

// ======================================================== 7. bounds

/// Class 5. Row budgets of 0 and 1: nothing to read answers on_empty, one row over refuses, and a
/// join target counts as a read.
#[test]
fn rt_rows_read_budgets_of_zero_and_one() {
    let budget = |n: usize| Context {
        limits: Limits {
            max_rows_read: n,
            ..Default::default()
        },
        ..Default::default()
    };
    let empty = mk();
    assert!(run_on(&empty, &shop_b(), &ask("revenue", &[]), &budget(0)).is_ok());
    let k = mk();
    let c = put(&k, "shop:customer", None, &[("region", text("EU"))], &[]);
    order(&k, None, "1.00", "2026-01-02T00:00:00Z", Some(c));
    assert!(matches!(
        run_on(&k, &shop_b(), &ask("revenue", &[]), &budget(0)),
        Err(ExecError::RowsRead { limit: 0 })
    ));
    assert!(run_on(&k, &shop_b(), &ask("revenue", &[]), &budget(1)).is_ok());
    // the order and its customer: two reads
    assert!(matches!(
        run_on(&k, &shop_b(), &ask("revenue", &["region"]), &budget(1)),
        Err(ExecError::RowsRead { limit: 1 })
    ));
    assert!(run_on(&k, &shop_b(), &ask("revenue", &["region"]), &budget(2)).is_ok());
}

/// Class 5. A deadline of 0 refuses as soon as any millisecond passes, and only then.
#[test]
fn rt_a_zero_deadline() {
    let k = mk();
    shop_data(&k, None);
    let zero = |clock: &dyn Clock| {
        let ctx = Context {
            limits: Limits {
                deadline_ms: Some(0),
                ..Default::default()
            },
            clock: Some(clock),
            ..Default::default()
        };
        run_on(&k, &shop_b(), &ask("revenue", &[]), &ctx).map(|a| table(&a))
    };
    assert!(zero(&Frozen).is_ok());
    assert!(matches!(
        zero(&Step(AtomicU64::new(0))),
        Err(ExecError::Deadline { limit_ms: 0 })
    ));
}

/// Class 5. A question cannot raise a server limit, and the index cap is never the question's.
#[test]
fn rt_a_question_neither_raises_limits_nor_moves_the_index_cap() {
    let server = Limits {
        max_rows_read: 10,
        max_rows_per_group: 10,
        max_groups: 10,
        max_bytes: 10,
        deadline_ms: Some(10),
        max_index_entries: 10,
    };
    let asked = Limits {
        max_rows_read: usize::MAX,
        max_rows_per_group: usize::MAX,
        max_groups: usize::MAX,
        max_bytes: usize::MAX,
        deadline_ms: None,
        max_index_entries: 1,
    };
    assert_eq!(server.lower(&asked), server);
    let open = Limits {
        deadline_ms: None,
        ..server.clone()
    };
    assert_eq!(
        open.lower(&Limits {
            deadline_ms: Some(u64::MAX),
            ..asked
        })
        .deadline_ms,
        Some(u64::MAX),
        "a server with no deadline takes the question's"
    );
}

/// The metrics of a Fibonacci-shaped derived graph: `f0` and `f1` count orders, and each
/// `f{i}` adds `f{i-1}` and `f{i-2}`. `n + 1` metrics; the plan tree has fib(n) leaves.
fn fibonacci(n: usize) -> OntologyDef {
    let mut d = shop_b();
    for id in ["f0", "f1"] {
        let mut m = metric(
            id,
            agg(AggFunc::Count, prop("Order", "status")),
            Aggregation::Additive,
        );
        m.status = DefinitionStatus::Published;
        m.time = ontology_shop::timed("Order", "placed_at");
        d.metrics.push(m);
    }
    for i in 2..=n {
        let mut m = metric(
            &format!("f{i}"),
            MetricExpr::Arith {
                op: ArithOp::Add,
                left: Box::new(MetricExpr::Metric(format!("f{}", i - 1))),
                right: Box::new(MetricExpr::Metric(format!("f{}", i - 2))),
            },
            Aggregation::Derived,
        );
        m.status = DefinitionStatus::Published;
        m.on_empty = Some(OnEmpty::Zero);
        d.metrics.push(m);
    }
    d
}

fn plan_nodes(p: &MetricPlan) -> usize {
    let mut n = 0;
    let mut todo = vec![p];
    while let Some(p) = todo.pop() {
        n += 1;
        if let PlanBody::Derived(parts) = &p.body {
            todo.extend(parts);
        }
    }
    n
}

/// REDTEAM FAIL — class 5 (bounded before budget).
/// Claim: "Rows, bytes, the deadline ... all work". A published ontology of 23 small metrics,
/// each the sum of the previous two, plans into a tree of tens of thousands of nodes (it doubles
/// roughly every 1.6 metrics added), before any limit or the deadline applies: `answerable`
/// builds it, `run` builds it again to compare, and the executor prepares and evaluates every
/// node. Any caller may ask the top metric. A 1 ms deadline does not stop it.
#[test]
fn rt_redteam_fail_a_derived_metric_graph_plans_exponentially_before_any_limit() {
    let n = 22;
    let d = fibonacci(n);
    let q = ask(&format!("f{n}"), &[]);
    let started = std::time::Instant::now();
    let planned = plan(&d, &q);
    let plan_ms = started.elapsed().as_millis();
    let nodes = planned.as_ref().map(plan_nodes).unwrap_or(0);
    let k = mk();
    shop_data(&k, None);
    let ctx = Context {
        limits: Limits {
            deadline_ms: Some(1),
            ..Default::default()
        },
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let r = query(&k, &alice(), None, &d, &q, &ctx);
    let query_ms = started.elapsed().as_millis();
    eprintln!(
        "fibonacci({n}): {} metrics, {nodes} plan nodes, plan {plan_ms} ms, query {query_ms} ms -> {:?}",
        d.metrics.len(),
        r.as_ref().map(table).map_err(|e| e.code())
    );
    assert!(
        nodes <= 64 * d.metrics.len(),
        "{nodes} plan nodes from {} metrics, built before any limit",
        d.metrics.len()
    );
}

// ======================================================== 8. snapshot

/// Class 7 (probed for the snapshot/live-index gap; passes at 06367e7f: the old index entry
/// stays and the row is read at the snapshot). A row deleted after the snapshot is still read by
/// an answer pinned to that snapshot.
#[test]
fn rt_a_row_deleted_after_the_snapshot_is_still_read_at_it() {
    let k = mk();
    let orders = shop_data(&k, None);
    let s = k.snapshot_now();
    k.forget(alice(), &orders[0], ForgetMode::Tombstone, None, None)
        .unwrap();
    let ctx = Context {
        snapshot: Some(s),
        ..Default::default()
    };
    let a = run_on(&k, &shop_b(), &ask("revenue", &[]), &ctx).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("", "200.00")]),
        "the 100.00 order existed at the snapshot"
    );
}

/// Class 7 (probed for the snapshot/live-index gap; passes at 06367e7f). A row re-typed out of
/// the container after the snapshot is still read by an answer pinned to that snapshot.
#[test]
fn rt_a_row_retyped_after_the_snapshot_is_still_read_at_it() {
    let k = mk();
    let orders = shop_data(&k, None);
    let s = k.snapshot_now();
    let mut req = RememberRequest::update(alice(), orders[0], meta("shop:archived_order", None));
    req.properties.insert("amount".into(), text("100.00"));
    req.properties.insert("status".into(), text("paid"));
    req.properties
        .insert("placed_at".into(), text("2026-01-10T12:00:00Z"));
    k.remember(req).unwrap();
    let ctx = Context {
        snapshot: Some(s),
        ..Default::default()
    };
    let a = run_on(&k, &shop_b(), &ask("revenue", &[]), &ctx).unwrap();
    assert_eq!(
        table(&a),
        pairs(&[("", "200.00")]),
        "the order was an order at the snapshot"
    );
}

/// Class 7. Writers racing a pinned query (new rows, updates of read rows) never change it.
#[test]
fn rt_concurrent_writes_never_change_a_pinned_answer() {
    let k = mk();
    let orders = shop_data(&k, None);
    let s = k.snapshot_now();
    let ctx = Context {
        snapshot: Some(s),
        ..Default::default()
    };
    let d = shop_b();
    let q = ask("revenue", &["region"]);
    let first = run_on(&k, &d, &q, &ctx).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let stop = &stop;
        let kk = &k;
        let writer = scope.spawn(move || {
            let mut i = 0u64;
            while !stop.load(SeqCst) {
                order(kk, None, "3.00", "2026-01-05T00:00:00Z", None);
                let mut req = RememberRequest::update(
                    alice(),
                    orders[(i % 4) as usize],
                    meta("shop:order", None),
                );
                req.properties.insert("amount".into(), text("0.01"));
                req.properties.insert("status".into(), text("paid"));
                req.properties
                    .insert("placed_at".into(), text("2026-01-10T12:00:00Z"));
                let _ = kk.remember(req);
                i += 1;
            }
            i
        });
        for _ in 0..30 {
            let a = run_on(&k, &d, &q, &ctx).unwrap();
            assert_eq!(table(&a), table(&first));
            assert_eq!(a.provenance.snapshot, s);
        }
        stop.store(true, SeqCst);
        assert!(writer.join().unwrap() > 0);
    });
}
