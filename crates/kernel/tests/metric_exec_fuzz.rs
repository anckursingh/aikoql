//! PR 11 C9: seeded fuzz of metric questions against a real kernel.
//!
//! - Every answer equals an independent brute-force oracle over the same rows: a naive join along
//!   the stored edges, the question's filters and window applied by hand, groups keyed by hand and
//!   ordered by value (nulls last). The oracle reuses `evaluate` for the aggregation (PR 10 tested
//!   it), never the planner or the executor.
//! - Random and hostile questions (unknown and markup names, every literal kind, garbage windows,
//!   long group_by lists) never panic, end in a known code, and no finding repeats what was sent.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::Literal;
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv};
use aikoql_kernel::knowledge::metric_plan::{
    Category, FilterOp, Question, QuestionFilter, TimeWindow,
};
use aikoql_kernel::metric_exec::{answerable, query, Answer, Context, ExecError};
use aikoql_kernel::*;
use ontology_shop::shop_b;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::sync::Arc;

/// A small deterministic generator, so a failing seed replays exactly.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn admin() -> Subject {
    Subject::with_roles("root", &["admin"])
}

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn put(k: &Kernel, ty: &str, props: Vec<(&str, Value)>, edge: Option<(&str, KOID)>) -> KOID {
    let mut req = RememberRequest::create(
        admin(),
        Metadata {
            type_name: ty.into(),
            tenant: None,
            schema_version: 1,
            tags: vec![],
        },
    );
    for (key, v) in props {
        req.properties.insert(key.into(), v);
    }
    if let Some((rel, target)) = edge {
        req.relationships.push(RelationshipRef {
            rel_type: rel.into(),
            target,
            direction: Direction::Outbound,
        });
    }
    k.remember(req).unwrap().koid
}

const REGIONS: [&str; 4] = ["EU", "IN", "US", "APAC"];
const SEGMENTS: [&str; 2] = ["smb", "ent"];
const SKUS: [&str; 3] = ["A", "B", "C"];
const STATUSES: [&str; 3] = ["paid", "cancelled", "open"];
const DATES: [&str; 6] = [
    "2026-01-01",
    "2026-01-31",
    "2026-02-15",
    "2026-03-01",
    "2026-04-01",
    "2027-01-01",
];

fn amount(g: &mut Gen) -> Value {
    if g.chance(10) {
        return Value::Null;
    }
    text(&format!("{}.{:02}", g.below(500), g.below(100)))
}

/// Customers (some with no region or segment), orders (some with a null amount or no customer)
/// and lines (some on no order), every reference a single edge.
fn data(k: &Kernel, g: &mut Gen) {
    let customers: Vec<KOID> = (0..g.below(6))
        .map(|_| {
            let mut props = vec![];
            if g.chance(85) {
                props.push(("region", text(g.pick(&REGIONS))));
            }
            if g.chance(85) {
                props.push(("segment", text(g.pick(&SEGMENTS))));
            }
            put(k, "shop:customer", props, None)
        })
        .collect();
    let orders: Vec<KOID> = (0..g.below(18))
        .map(|_| {
            // placed between 2026-01-01 and about 2026-04-10, at any hour
            let day = g.below(100) as i64;
            let at = chrono_like(day, g.below(24));
            let edge =
                (!customers.is_empty() && g.chance(85)).then(|| ("placed_by", *g.pick(&customers)));
            put(
                k,
                "shop:order",
                vec![
                    ("amount", amount(g)),
                    ("status", text(g.pick(&STATUSES))),
                    ("placed_at", text(&at)),
                ],
                edge,
            )
        })
        .collect();
    for _ in 0..g.below(18) {
        let edge = (!orders.is_empty() && g.chance(85)).then(|| ("line_of", *g.pick(&orders)));
        put(
            k,
            "shop:orderline",
            vec![("sku", text(g.pick(&SKUS))), ("line_amount", amount(g))],
            edge,
        );
    }
}

/// `2026-01-01` plus `day` days, at `hour`:00 UTC, as RFC 3339.
fn chrono_like(day: i64, hour: u64) -> String {
    let (y, m, d) = civil(day + days_from_civil(2026, 1, 1));
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:00:00Z")
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

// ---- questions ----------------------------------------------------------------------------------

/// The metrics the oracle evaluates, with the dimensions each declares.
fn declared(metric: &str) -> &'static [&'static str] {
    match metric {
        "revenue" => &["region", "sku"],
        "order_count" => &["region"],
        "line_revenue" => &["sku", "region"],
        _ => &[],
    }
}

fn values_of(dim: &str) -> &'static [&'static str] {
    match dim {
        "region" => &REGIONS,
        "segment" => &SEGMENTS,
        _ => &SKUS,
    }
}

fn op(g: &mut Gen) -> FilterOp {
    *g.pick(&[
        FilterOp::Eq,
        FilterOp::Ne,
        FilterOp::Lt,
        FilterOp::Le,
        FilterOp::Gt,
        FilterOp::Ge,
    ])
}

/// A well-formed question over declared dimensions, with filters, a window and a grain.
fn valid_question(g: &mut Gen) -> Question {
    let metric = *g.pick(&["revenue", "order_count", "line_revenue"]);
    let dims = declared(metric);
    let mut group_by: Vec<String> = vec![];
    for d in dims {
        if g.chance(40) {
            group_by.push(d.to_string());
        }
    }
    let filters = (0..g.below(3))
        .map(|_| {
            let d = *g.pick(dims);
            QuestionFilter {
                dimension: d.into(),
                op: op(g),
                value: Literal::Text(g.pick(values_of(d)).to_string()),
            }
        })
        .collect();
    let time = g.chance(60).then(|| {
        let bound = |g: &mut Gen| g.chance(50).then(|| g.pick(&DATES).to_string());
        TimeWindow {
            from: bound(g),
            to: bound(g),
            grain: g
                .chance(60)
                .then(|| g.pick(&["day", "month", "quarter", "year"]).to_string()),
        }
    });
    Question {
        metric: metric.into(),
        group_by,
        filters,
        time,
    }
}

// ---- the oracle -----------------------------------------------------------------------------------

type Row = BTreeMap<String, PropertyMap>;

/// The one target of `rel` from `ko`, if it has exactly one.
fn follow(k: &Kernel, ko: &KnowledgeObject, rel: &str) -> Option<KnowledgeObject> {
    let targets: Vec<&RelationshipRef> = ko
        .relationships
        .iter()
        .filter(|r| r.rel_type == rel && r.direction == Direction::Outbound)
        .collect();
    match targets.as_slice() {
        [one] => k.get(admin(), &one.target).ok(),
        _ => None,
    }
}

/// Every grain row of `metric` with the classes it joins, by walking edges by hand.
fn rows(k: &Kernel, metric: &str) -> Vec<Row> {
    let line_grain = metric == "line_revenue";
    let ty = if line_grain {
        "shop:orderline"
    } else {
        "shop:order"
    };
    k.scan_by_type(&admin(), ty)
        .unwrap()
        .into_iter()
        .map(|ko| {
            let mut row = Row::new();
            let order = if line_grain {
                let o = follow(k, &ko, "line_of");
                row.insert("OrderLine".into(), ko.properties.clone());
                o
            } else {
                Some(ko)
            };
            if let Some(o) = order {
                if let Some(c) = follow(k, &o, "placed_by") {
                    row.insert("Customer".into(), c.properties.clone());
                }
                row.insert("Order".into(), o.properties.clone());
            }
            row
        })
        .collect()
}

fn dim_value(row: &Row, dim: &str) -> Option<String> {
    let (class, prop) = match dim {
        "region" => ("Customer", "region"),
        "segment" => ("Customer", "segment"),
        _ => ("OrderLine", "sku"),
    };
    match row.get(class)?.get(prop)? {
        Value::Text(s) => Some(s.clone()),
        _ => None,
    }
}

fn holds(op: FilterOp, have: &str, want: &str) -> bool {
    match op {
        FilterOp::Eq => have == want,
        FilterOp::Ne => have != want,
        FilterOp::Lt => have < want,
        FilterOp::Le => have <= want,
        FilterOp::Gt => have > want,
        FilterOp::Ge => have >= want,
    }
}

/// The UTC date of the order's placed_at, as YYYY-MM-DD.
fn placed(row: &Row) -> Option<String> {
    match row.get("Order")?.get("placed_at")? {
        Value::Text(s) => Some(s[..10].to_string()),
        _ => None,
    }
}

fn bucket(date: &str, grain: &str) -> String {
    let (y, m) = (&date[..4], date[5..7].parse::<u32>().unwrap());
    match grain {
        "day" => date.to_string(),
        "month" => format!("{y}-{m:02}-01"),
        "quarter" => format!("{y}-{:02}-01", (m - 1) / 3 * 3 + 1),
        _ => format!("{y}-01-01"),
    }
}

/// (key, value, rows) per group, in value order with nulls last.
type Table = Vec<(Vec<Option<String>>, String, usize)>;

fn oracle(k: &Kernel, def: &OntologyDef, q: &Question) -> Table {
    let grain = q.time.as_ref().and_then(|w| w.grain.clone());
    let mut groups: BTreeMap<Vec<(bool, String)>, Vec<Row>> = BTreeMap::new();
    for row in rows(k, &q.metric) {
        let kept = q.filters.iter().all(|f| {
            let Literal::Text(want) = &f.value else {
                unreachable!()
            };
            dim_value(&row, &f.dimension).is_some_and(|have| holds(f.op, &have, want))
        });
        let in_window = q.time.as_ref().is_none_or(|w| {
            let Some(day) = placed(&row) else {
                return w.from.is_none() && w.to.is_none();
            };
            w.from.as_ref().is_none_or(|f| day.as_str() >= f.as_str())
                && w.to.as_ref().is_none_or(|t| day.as_str() < t.as_str())
        });
        if !kept || !in_window {
            continue;
        }
        let mut key: Vec<Option<String>> = q.group_by.iter().map(|d| dim_value(&row, d)).collect();
        if let Some(gr) = &grain {
            key.push(placed(&row).map(|d| bucket(&d, gr)));
        }
        // nulls last, then by text
        let order = key
            .iter()
            .map(|v| (v.is_none(), v.clone().unwrap_or_default()))
            .collect();
        groups.entry(order).or_default().push(row);
    }
    let ungrouped = q.group_by.is_empty() && grain.is_none();
    if ungrouped && groups.is_empty() {
        groups.insert(vec![], vec![]);
    }
    let env = EvalEnv::default();
    groups
        .into_iter()
        .filter_map(|(order, rows)| {
            let e = evaluate(def, &q.metric, &rows, &env).unwrap();
            let key = order
                .into_iter()
                .map(|(null, v)| (!null).then_some(v))
                .collect();
            (ungrouped || e.counted > 0).then(|| (key, e.value.to_string(), e.contributed))
        })
        .collect()
}

fn table(a: &Answer) -> Table {
    a.groups
        .iter()
        .map(|g| {
            let key = g
                .key
                .iter()
                .map(|(_, v)| match v {
                    Value::Null => None,
                    Value::Text(s) => Some(s.clone()),
                    other => panic!("a key of another kind: {other:?}"),
                })
                .collect();
            (key, g.value.to_string(), g.rows)
        })
        .collect()
}

fn store(seed: u64) -> Kernel {
    let clock = Arc::new(ManualClock::new(10_000));
    let k = Kernel::open(Arc::new(MemoryEngine::new()), clock, seed).unwrap();
    data(&k, &mut Gen(seed | 1));
    k
}

const CODES: &[&str] = &[
    "unanswerable",
    "evidence_insufficient",
    "invalid_question",
    "unsupported",
    "fan_out",
    "stored_value_invalid",
    "overflow",
];

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: proptest::test_runner::RngSeed::Fixed(0xC9),
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_answer_equals_the_brute_force_oracle(seed in 1u64..u64::MAX) {
        let k = store(seed);
        let def = shop_b();
        let mut g = Gen(seed.rotate_left(17) | 1);
        for _ in 0..4 {
            let q = valid_question(&mut g);
            let inverted = q.time.as_ref().is_some_and(|w| match (&w.from, &w.to) {
                (Some(f), Some(t)) => f >= t,
                _ => false,
            });
            let fans = q.metric != "line_revenue"
                && (q.group_by.iter().any(|d| d == "sku")
                    || q.filters.iter().any(|f| f.dimension == "sku"));
            match query(&k, &admin(), None, &def, &q, &Context::default()) {
                Ok(a) => {
                    prop_assert!(!fans && !inverted, "{q:?} answered");
                    prop_assert_eq!(table(&a), oracle(&k, &def, &q), "{:?}", q);
                }
                Err(ExecError::Invalid(_)) if inverted => {}
                Err(ExecError::Refused(f)) if fans => {
                    prop_assert!(f.iter().any(|f| f.category == Category::RelationshipMissing));
                }
                Err(e) => prop_assert!(false, "{q:?}: {} {e:?}", e.code()),
            }
        }
    }

    #[test]
    fn a_random_or_hostile_question_never_panics_and_never_echoes(
        seed in 1u64..u64::MAX,
        name in prop_oneof![
            Just("revenue".to_string()),
            Just("<img src=x onerror=alert(1)>".to_string()),
            "\\PC{0,40}",
            Just("é".repeat(2000)),
        ],
        dims in proptest::collection::vec(
            prop_oneof![Just("region".to_string()), Just("sku".to_string()),
                        Just("<script>x</script>".to_string()), "\\PC{0,12}"],
            0..40,
        ),
        bound in prop_oneof![Just(None), Just(Some("2026-02-30".to_string())),
                             Just(Some("not a date".to_string())), Just(Some("2026-01-01".to_string())),
                             "\\PC{0,20}".prop_map(Some)],
        grain in prop_oneof![Just(None), Just(Some("month".to_string())),
                             Just(Some("fortnight".to_string())), "\\PC{0,8}".prop_map(Some)],
    ) {
        let k = store(seed);
        let def = shop_b();
        let mut g = Gen(seed | 1);
        let literal = |g: &mut Gen| match g.below(7) {
            0 => Literal::Int(g.next() as i64),
            1 => Literal::Bool(g.chance(50)),
            2 => Literal::Decimal("1e400".into()),
            3 => Literal::Date("2026-13-40".into()),
            4 => Literal::Timestamp("yesterday".into()),
            5 => Literal::Text("<b>x</b>".into()),
            _ => Literal::Text("EU".into()),
        };
        let filters = (0..g.below(6))
            .map(|i| QuestionFilter {
                dimension: dims.get(i as usize).cloned().unwrap_or_else(|| "region".into()),
                op: op(&mut g),
                value: literal(&mut g),
            })
            .collect();
        let q = Question {
            metric: name.clone(),
            group_by: dims.clone(),
            filters,
            time: (bound.is_some() || grain.is_some()).then(|| TimeWindow {
                from: bound.clone(),
                to: None,
                grain: grain.clone(),
            }),
        };
        let sent: Vec<&str> = std::iter::once(name.as_str())
            .chain(dims.iter().map(String::as_str))
            .chain(bound.as_deref())
            .chain(grain.as_deref())
            .filter(|s| s.contains('<') || s.chars().count() > 64)
            .collect();
        for result in [
            answerable(&k, &admin(), None, &def, &q, &Context::default()).map(|_| ()),
            query(&k, &admin(), None, &def, &q, &Context::default()).map(|_| ()),
        ] {
            let Err(e) = result else { continue };
            prop_assert!(CODES.contains(&e.code()), "{} {e:?}", e.code());
            if let ExecError::Refused(f) = &e {
                prop_assert!(!f.is_empty());
            }
            // what a surface may show: an invalid or unsupported message, an evaluation error's
            // text, every finding
            let mut shown: Vec<String> = e.findings().iter().map(|f| f.message.clone()).collect();
            match &e {
                ExecError::Invalid(m) => shown.push(m.clone()),
                ExecError::Unsupported(m) => shown.push(m.to_string()),
                ExecError::Eval(inner) => shown.push(inner.to_string()),
                _ => {}
            }
            for text in &shown {
                for s in &sent {
                    prop_assert!(!text.contains(s), "echoes {s:?} in {text}");
                }
            }
        }
    }
}
