//! PR 10 C6: the evaluator agrees with the checker. For random metrics over random rows of the
//! declared kinds, a metric the checker accepts evaluates to a value of exactly the checker's
//! kind (a decimal at its scale and within its precision), null only where the type is
//! nullable, and the only errors are an overflow and, for amounts in a per-row currency (PR 11
//! R11), a missing or malformed row code or a missing rate, none of which echoes the stored code.

mod ontology_shop;

use aikoql_kernel::knowledge::metric::{AggFunc, ArithOp, CmpOp, Kind, Literal};
use aikoql_kernel::knowledge::metric_eval::{evaluate, EvalEnv, EvalError, MetricRow, MetricValue};
use aikoql_kernel::{Aggregation, MetricExpr, OnEmpty, OntologyDef, PropertyMap, Value};
use ontology_shop::{class, lit, metric, prop, shop};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestRunner};
use std::cell::Cell;
use std::collections::BTreeMap;

fn def() -> OntologyDef {
    let mut d = shop();
    let order = d.classes.get_mut("Order").unwrap();
    for p in ["paid", "weight", "net", "code"] {
        order.properties.push(p.into());
    }
    class(
        &mut d,
        "Tmp",
        &[
            ("paid", "Bool"),
            ("weight", "Float"),
            ("net", "Float"),
            ("code", "Text"),
        ],
    );
    d.classes.remove("Tmp");
    // R11: an amount whose currency is each row's `code`
    let net = d.property_defs.get_mut("net").unwrap();
    net.decimal = Some((18, 2));
    net.currency_property = Some("code".into());
    class(
        &mut d,
        "FxRate",
        &[
            ("from_currency", "Text"),
            ("to_currency", "Text"),
            ("rate", "Float"),
        ],
    );
    d
}

fn rates() -> BTreeMap<String, Vec<PropertyMap>> {
    let rate = |from: &str, r: &str| {
        let mut p = PropertyMap::new();
        p.insert("from_currency".into(), Value::Text(from.into()));
        p.insert("to_currency".into(), Value::Text("USD".into()));
        p.insert("rate".into(), Value::Text(r.into()));
        p
    };
    BTreeMap::from([(
        "FxRate".to_string(),
        vec![rate("EUR", "1.084500"), rate("INR", "0.012010")],
    )])
}

const PROPS: [&str; 8] = [
    "amount",
    "quantity",
    "status",
    "weight",
    "paid",
    "placed_at",
    "net",
    "code",
];

fn leaf() -> impl Strategy<Value = MetricExpr> {
    prop_oneof![
        8 => prop::sample::select(PROPS.to_vec()).prop_map(|p| prop("Order", p)),
        1 => (-5i64..5).prop_map(|i| lit(Literal::Int(i))),
        1 => prop::sample::select(vec!["0.5", "2", "-1.25", "0.001", "100.00"])
            .prop_map(|d| lit(Literal::Decimal(d.into()))),
        1 => Just(lit(Literal::Text("paid".into()))),
        1 => any::<bool>().prop_map(|b| lit(Literal::Bool(b))),
        1 => Just(lit(Literal::Null)),
    ]
}

fn arith() -> impl Strategy<Value = ArithOp> {
    prop::sample::select(vec![ArithOp::Add, ArithOp::Sub, ArithOp::Mul, ArithOp::Div])
}

fn cmp() -> impl Strategy<Value = CmpOp> {
    prop::sample::select(vec![CmpOp::Eq, CmpOp::Ne, CmpOp::Lt, CmpOp::Ge])
}

fn cast_to() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["int", "float", "text", "decimal(10,3)"])
}

/// A per-row expression.
fn row_expr() -> impl Strategy<Value = MetricExpr> {
    leaf().prop_recursive(2, 8, 2, |inner| {
        prop_oneof![
            (arith(), inner.clone(), inner.clone()).prop_map(|(op, l, r)| MetricExpr::Arith {
                op,
                left: Box::new(l),
                right: Box::new(r)
            }),
            (cmp(), inner.clone(), inner.clone()).prop_map(|(op, l, r)| MetricExpr::Compare {
                op,
                left: Box::new(l),
                right: Box::new(r)
            }),
            prop::collection::vec(inner.clone(), 2..3).prop_map(MetricExpr::And),
            prop::collection::vec(inner.clone(), 2..3).prop_map(MetricExpr::Or),
            inner.clone().prop_map(|e| MetricExpr::Not(Box::new(e))),
            (inner.clone(), inner.clone(), inner.clone()).prop_map(|(c, a, b)| MetricExpr::If {
                cond: Box::new(c),
                then: Box::new(a),
                otherwise: Box::new(b)
            }),
            (inner, cast_to()).prop_map(|(e, to)| MetricExpr::Call {
                function: "cast".into(),
                args: vec![e, lit(Literal::Text(to.into()))]
            }),
        ]
    })
}

fn func() -> impl Strategy<Value = AggFunc> {
    prop::sample::select(vec![
        AggFunc::Sum,
        AggFunc::Count,
        AggFunc::CountDistinct,
        AggFunc::Min,
        AggFunc::Max,
        AggFunc::Avg,
    ])
}

/// A metric expression: aggregates of row expressions, combined.
fn metric_expr() -> impl Strategy<Value = MetricExpr> {
    // most random filters and sums are refused (ONT-TYPE-009, -001); bias toward ones that check
    let condition = prop_oneof![
        Just(prop("Order", "paid")),
        (cmp(), leaf(), leaf()).prop_map(|(op, l, r)| MetricExpr::Compare {
            op,
            left: Box::new(l),
            right: Box::new(r)
        }),
        row_expr(),
    ];
    let convert = |e: MetricExpr| MetricExpr::Call {
        function: "convert_currency".into(),
        args: vec![
            e,
            lit(Literal::Text("USD".into())),
            lit(Literal::Text("FxRate".into())),
        ],
    };
    let numeric = prop_oneof![
        prop::sample::select(vec!["amount", "quantity", "weight", "net"])
            .prop_map(|p| prop("Order", p)),
        // per-row amounts, alone or combined, converted (or not: then refused)
        (prop::bool::ANY, row_expr()).prop_map(move |(direct, e)| {
            let net = prop("Order", "net");
            convert(if direct {
                net
            } else {
                MetricExpr::Arith {
                    op: ArithOp::Sub,
                    left: Box::new(net),
                    right: Box::new(e),
                }
            })
        }),
        (
            arith(),
            prop::sample::select(vec!["amount", "quantity"]),
            leaf()
        )
            .prop_map(|(op, p, r)| MetricExpr::Arith {
                op,
                left: Box::new(prop("Order", p)),
                right: Box::new(r)
            }),
        row_expr(),
    ];
    let aggregate =
        (func(), numeric, prop::option::of(condition)).prop_map(|(f, a, filter)| MetricExpr::Agg {
            func: f,
            arg: Box::new(a),
            filter: filter.map(Box::new),
        });
    aggregate.prop_recursive(2, 6, 2, |inner| {
        prop_oneof![
            (arith(), inner.clone(), inner.clone()).prop_map(|(op, l, r)| MetricExpr::Arith {
                op,
                left: Box::new(l),
                right: Box::new(r)
            }),
            (inner, cast_to()).prop_map(|(e, to)| MetricExpr::Call {
                function: "cast".into(),
                args: vec![e, lit(Literal::Text(to.into()))]
            }),
        ]
    })
}

fn row() -> impl Strategy<Value = MetricRow> {
    let maybe = |s: BoxedStrategy<Value>| prop_oneof![1 => Just(Value::Null), 4 => s];
    (
        maybe(
            (-99_999_999_999i64..99_999_999_999, prop::bool::ANY)
                .prop_map(|(c, text)| {
                    let s = format!(
                        "{}{}.{:02}",
                        if c < 0 { "-" } else { "" },
                        c.abs() / 100,
                        c.abs() % 100
                    );
                    if text {
                        Value::Text(s)
                    } else {
                        Value::Float(s.parse().unwrap())
                    }
                })
                .boxed(),
        ),
        maybe((-1_000i64..1_000).prop_map(Value::Int).boxed()),
        maybe(
            prop::sample::select(vec!["paid", "open", ""])
                .prop_map(|s| Value::Text(s.into()))
                .boxed(),
        ),
        maybe((-1e6f64..1e6).prop_map(Value::Float).boxed()),
        maybe(any::<bool>().prop_map(Value::Bool).boxed()),
        maybe(
            (0i64..4_000_000_000)
                .prop_map(|s| Value::Text(stamp(s)))
                .boxed(),
        ),
        maybe(
            (-99_999_999i64..99_999_999)
                .prop_map(|c| {
                    let sign = if c < 0 { "-" } else { "" };
                    Value::Text(format!("{sign}{}.{:02}", c.abs() / 100, c.abs() % 100))
                })
                .boxed(),
        ),
        // mostly valid codes, with a code the rate table lacks and malformed ones
        maybe(
            prop::sample::select(vec!["EUR", "EUR", "INR", "USD", "USD", "GBP", "eur", "<b>"])
                .prop_map(|s| Value::Text(s.into()))
                .boxed(),
        ),
    )
        .prop_map(|(a, q, st, w, p, t, n, c)| {
            let mut o = PropertyMap::new();
            for (k, v) in PROPS.iter().zip([a, q, st, w, p, t, n, c]) {
                o.insert(k.to_string(), v);
            }
            MetricRow::from([("Order".to_string(), o)])
        })
}

fn stamp(secs: i64) -> String {
    let (d, r) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let date = MetricValue::Date(d).to_string();
    format!("{date}T{:02}:{:02}:{:02}Z", r / 3600, r / 60 % 60, r % 60)
}

fn digits(v: &str) -> usize {
    v.bytes().filter(u8::is_ascii_digit).count()
}

#[test]
fn a_checked_metric_evaluates_to_its_checked_type() {
    let accepted = Cell::new(0usize);
    let mut runner = TestRunner::new(Config {
        cases: 8000,
        rng_seed: RngSeed::Fixed(0x50D),
        failure_persistence: None,
        ..Config::default()
    });
    let on_empty = prop::sample::select(vec![
        None,
        Some(OnEmpty::Null),
        Some(OnEmpty::Null),
        Some(OnEmpty::Zero),
        Some(OnEmpty::Zero),
    ]);
    let cases = (metric_expr(), prop::collection::vec(row(), 0..6), on_empty);
    let result = runner.run(&cases, |(e, rows, on_empty)| {
        let mut d = def();
        let mut m = metric("m", e.clone(), Aggregation::NonAdditive);
        m.on_empty = on_empty;
        d.metrics.push(m);
        let tables = rates();
        let env = EvalEnv {
            rate_tables: Some(&tables),
            ..EvalEnv::default()
        };
        let got = evaluate(&d, "m", &rows, &env);
        // validation requires on_empty, so an undeclared one never runs
        if on_empty.is_none() {
            prop_assert!(matches!(got, Err(EvalError::NotChecked(_))), "{:?}", got);
            return Ok(());
        }
        let out = match got {
            // the checker refused it, or a value did not fit
            Err(EvalError::NotChecked(_) | EvalError::Overflow) => return Ok(()),
            // a row's currency code is missing or malformed, or the table has no such rate:
            // declared typed errors, and none of them may carry the stored code
            Err(e @ (EvalError::CurrencyCode { .. } | EvalError::Rates { .. })) => {
                let msg = e.to_string();
                prop_assert!(!msg.contains("<b>") && !msg.contains("eur"), "{msg}");
                accepted.set(accepted.get() + 1); // the checker accepted it; a row stopped it
                return Ok(());
            }
            Err(other) => return Err(TestCaseError::fail(format!("{other:?} for {e:?}"))),
            Ok(out) => out,
        };
        accepted.set(accepted.get() + 1);
        let (v, ty) = (&out.value, &out.ty);
        let ok = match (&ty.kind, v) {
            (_, MetricValue::Null) => ty.nullable,
            (Kind::Int, MetricValue::Int(_))
            | (Kind::Float, MetricValue::Float(_))
            | (Kind::Text, MetricValue::Text(_))
            | (Kind::Bool, MetricValue::Bool(_))
            | (Kind::Date, MetricValue::Date(_))
            | (Kind::Timestamp, MetricValue::Timestamp(_)) => true,
            (Kind::Decimal { precision, scale }, MetricValue::Decimal(x)) => {
                x.scale() == *scale
                    && digits(&x.to_string()) <= (*precision as usize).max(*scale as usize + 1)
            }
            _ => false,
        };
        prop_assert!(ok, "{:?} is not {:?} for {:?}", v, ty, e);
        Ok(())
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    // a generator the checker refuses every time would prove nothing
    assert!(
        accepted.get() >= 800,
        "only {} of 8000 metrics checked",
        accepted.get()
    );
}
